#!/usr/bin/env bash
set -euo pipefail

MODE=${1:-}
case "$MODE" in
  upgrade|rollback) ;;
  *)
    echo "Usage: AWS_REGION=<region> [AWS_PROFILE=<profile>] $0 <upgrade|rollback>" >&2
    exit 2
    ;;
esac

: "${AWS_REGION:?Set AWS_REGION to the core stack Region}"
export AWS_DEFAULT_REGION="$AWS_REGION"
if [ -z "${AWS_PROFILE:-}" ]; then
  unset AWS_PROFILE
fi

MAKE=${MAKE:-make}
STACK_NAME=konductor-core
ROLLBACK_RESERVATIONS=()

physical_id() {
  local logical_id=$1
  local function_name
  if ! function_name=$(aws cloudformation describe-stack-resources \
    --stack-name "$STACK_NAME" \
    --logical-resource-id "$logical_id" \
    --query 'StackResources[0].PhysicalResourceId' \
    --output text); then
    echo "Failed to discover $logical_id in $STACK_NAME" >&2
    return 1
  fi
  if [ -z "$function_name" ] || [ "$function_name" = "None" ]; then
    echo "No physical resource found for $logical_id in $STACK_NAME" >&2
    return 1
  fi
  printf '%s\n' "$function_name"
}

reserved_concurrency() {
  aws lambda get-function-concurrency \
    --function-name "$1" \
    --query 'ReservedConcurrentExecutions' \
    --output text
}

template_admission_cap() {
  # Previous validators predate the override; their fixed template value is authoritative.
  awk '
    /^  PublishEventsAdmissionFunction:$/ {
      in_admission = 1
      found_admission = 1
      next
    }
    in_admission && /^  [^ ]/ {
      in_admission = 0
    }
    in_admission && /^      ReservedConcurrentExecutions:/ {
      if ($2 ~ /^[0-9]+$/) {
        print $2
        resolved = 1
      } else {
        dynamic = 1
      }
      exit
    }
    END {
      if (resolved) exit 0
      if (dynamic) {
        print "Deployment template admission reservation is not a fixed number" > "/dev/stderr"
        exit 1
      }
      if (found_admission) {
        print "0"
        exit 0
      }
      print "Deployment template does not declare PublishEventsAdmissionFunction" > "/dev/stderr"
      exit 1
    }
  ' konductor-core-stack.yaml
}

configured_admission_cap() {
  local rendered
  local override
  local -a overrides
  if ! rendered=$(python3 scripts/validate-config.py \
    --region "$AWS_REGION" \
    --skip-aws-checks \
    --render); then
    return 1
  fi
  read -r -a overrides <<< "$rendered"
  for override in "${overrides[@]}"; do
    case "$override" in
      PublishAdmissionConcurrencyCap=*)
        printf '%s\n' "${override#*=}"
        return 0
        ;;
    esac
  done
  template_admission_cap
}

release_reservation() {
  local function_name=$1
  local configured_cap=${2:-0}
  local reserved
  if ! reserved=$(reserved_concurrency "$function_name"); then
    echo "Failed to read reserved concurrency for $function_name" >&2
    return 1
  fi
  RELEASED_RESERVATION=$reserved
  if [ "$configured_cap" != "0" ] && [ "$reserved" = "$configured_cap" ]; then
    return 0
  fi
  if [ "$reserved" != "None" ]; then
    if ! aws lambda delete-function-concurrency --function-name "$function_name"; then
      echo "Failed to release reserved concurrency for $function_name" >&2
      return 1
    fi
  fi
  if ! reserved=$(reserved_concurrency "$function_name"); then
    echo "Failed to verify released concurrency for $function_name" >&2
    return 1
  fi
  if [ "$reserved" != "None" ]; then
    echo "$function_name still has reserved concurrency: $reserved" >&2
    return 1
  fi
}

restore_reservation() {
  local function_name=$1
  local expected=$2
  local label=$3
  local reserved
  if ! reserved=$(reserved_concurrency "$function_name"); then
    echo "Failed to verify $label after deployment" >&2
    return 1
  fi
  if [ "$reserved" != "$expected" ]; then
    if ! aws lambda put-function-concurrency \
      --function-name "$function_name" \
      --reserved-concurrent-executions "$expected"; then
      echo "Failed to restore $label reservation $expected after deployment" >&2
      return 1
    fi
    if ! reserved=$(reserved_concurrency "$function_name"); then
      echo "Failed to verify restored $label reservation after deployment" >&2
      return 1
    fi
  fi
  if [ "$reserved" != "$expected" ]; then
    echo "Expected $label reservation $expected after deployment, found $reserved" >&2
    return 1
  fi
  printf '%s: %s\n' "$label" "$reserved"
}

"$MAKE" validate-config

if ! ADMISSION_CAP=$(configured_admission_cap); then
  echo "Failed to read the configured admission concurrency cap" >&2
  exit 1
fi

if [ "$MODE" = "upgrade" ]; then
  ADMISSION_FUNCTION=$(physical_id PublishEventsAdmissionFunction)
  release_reservation "$ADMISSION_FUNCTION" "$ADMISSION_CAP"
else
  if ! CORE_FUNCTIONS=$(aws cloudformation list-stack-resources \
    --stack-name "$STACK_NAME" \
    --query "StackResourceSummaries[?ResourceType=='AWS::Lambda::Function' && ResourceStatus!='DELETE_COMPLETE'].PhysicalResourceId" \
    --output text); then
    echo "Failed to list Lambda functions in $STACK_NAME" >&2
    exit 1
  fi
  if [ -z "$CORE_FUNCTIONS" ] || [ "$CORE_FUNCTIONS" = "None" ]; then
    echo "No Lambda functions found in $STACK_NAME" >&2
    exit 1
  fi
  read -r -a FUNCTIONS <<< "${CORE_FUNCTIONS//$'\n'/ }"
  for FUNCTION_NAME in "${FUNCTIONS[@]}"; do
    release_reservation "$FUNCTION_NAME"
    ROLLBACK_RESERVATIONS+=("$RELEASED_RESERVATION")
  done
fi

"$MAKE" deploy-core

if [ "$MODE" = "upgrade" ]; then
  for LOGICAL_ID in PublishEventsAdmissionFunction PublishEventsFunction OAuthAuthorizerFunction; do
    FUNCTION_NAME=$(physical_id "$LOGICAL_ID")
    if ! RESERVED=$(reserved_concurrency "$FUNCTION_NAME"); then
      echo "Failed to verify $LOGICAL_ID after deployment" >&2
      exit 1
    fi
    if [ "$LOGICAL_ID" = "PublishEventsAdmissionFunction" ]; then
      EXPECTED_RESERVATION=$ADMISSION_CAP
      if [ "$EXPECTED_RESERVATION" = "0" ]; then
        EXPECTED_RESERVATION=None
      fi
      if [ "$RESERVED" != "$EXPECTED_RESERVATION" ] && [ "$ADMISSION_CAP" != "0" ]; then
        if ! aws lambda put-function-concurrency \
          --function-name "$FUNCTION_NAME" \
          --reserved-concurrent-executions "$ADMISSION_CAP"; then
          echo "Failed to restore admission reservation $ADMISSION_CAP after deployment" >&2
          exit 1
        fi
        if ! RESERVED=$(reserved_concurrency "$FUNCTION_NAME"); then
          echo "Failed to verify restored admission reservation after deployment" >&2
          exit 1
        fi
      fi
      if [ "$RESERVED" != "$EXPECTED_RESERVATION" ]; then
        echo "Expected admission reservation $EXPECTED_RESERVATION after deployment, found $RESERVED" >&2
        exit 1
      fi
    fi
    printf '%s: %s\n' "$LOGICAL_ID" "$RESERVED"
  done
else
  ADMISSION_FUNCTION=$(physical_id PublishEventsAdmissionFunction)
  if ! RESERVED=$(reserved_concurrency "$ADMISSION_FUNCTION"); then
    echo "Failed to verify admission reservation after rollback" >&2
    exit 1
  fi
  if [ "$RESERVED" != "$ADMISSION_CAP" ] && [ "$ADMISSION_CAP" != "0" ]; then
    if ! aws lambda put-function-concurrency \
      --function-name "$ADMISSION_FUNCTION" \
      --reserved-concurrent-executions "$ADMISSION_CAP"; then
      echo "Failed to restore admission reservation $ADMISSION_CAP after rollback" >&2
      exit 1
    fi
    if ! RESERVED=$(reserved_concurrency "$ADMISSION_FUNCTION"); then
      echo "Failed to verify restored admission reservation after rollback" >&2
      exit 1
    fi
  fi
  if [ "$ADMISSION_CAP" != "0" ] && [ "$RESERVED" != "$ADMISSION_CAP" ]; then
    echo "Expected admission reservation $ADMISSION_CAP after rollback, found $RESERVED" >&2
    exit 1
  fi
  printf 'PublishEventsAdmissionFunction: %s\n' "$RESERVED"
  for INDEX in "${!FUNCTIONS[@]}"; do
    FUNCTION_NAME=${FUNCTIONS[$INDEX]}
    if [ "$FUNCTION_NAME" = "$ADMISSION_FUNCTION" ]; then
      continue
    fi
    EXPECTED_RESERVATION=${ROLLBACK_RESERVATIONS[$INDEX]}
    if [ "$EXPECTED_RESERVATION" != "None" ]; then
      restore_reservation "$FUNCTION_NAME" "$EXPECTED_RESERVATION" "$FUNCTION_NAME"
    fi
  done
fi
