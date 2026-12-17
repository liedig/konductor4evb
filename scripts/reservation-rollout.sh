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

VALIDATE_COMMAND=${VALIDATE_COMMAND:-make validate-config}
DEPLOY_COMMAND=${DEPLOY_COMMAND:-make deploy-core}
STACK_NAME=${STACK_NAME:-konductor-core}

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

release_reservation() {
  local function_name=$1
  local reserved
  if ! reserved=$(reserved_concurrency "$function_name"); then
    echo "Failed to read reserved concurrency for $function_name" >&2
    return 1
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

bash -c "$VALIDATE_COMMAND"

if [ "$MODE" = "upgrade" ]; then
  ADMISSION_FUNCTION=$(physical_id PublishEventsAdmissionFunction)
  release_reservation "$ADMISSION_FUNCTION"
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
  read -r -a FUNCTIONS <<< "$CORE_FUNCTIONS"
  for FUNCTION_NAME in "${FUNCTIONS[@]}"; do
    release_reservation "$FUNCTION_NAME"
  done
fi

bash -c "$DEPLOY_COMMAND"

if [ "$MODE" = "upgrade" ]; then
  for LOGICAL_ID in PublishEventsAdmissionFunction PublishEventsFunction OAuthAuthorizerFunction; do
    FUNCTION_NAME=$(physical_id "$LOGICAL_ID")
    if ! RESERVED=$(reserved_concurrency "$FUNCTION_NAME"); then
      echo "Failed to verify $LOGICAL_ID after deployment" >&2
      exit 1
    fi
    printf '%s: %s\n' "$LOGICAL_ID" "$RESERVED"
  done
else
  ADMISSION_FUNCTION=$(physical_id PublishEventsAdmissionFunction)
  if ! RESERVED=$(reserved_concurrency "$ADMISSION_FUNCTION"); then
    echo "Failed to verify admission reservation after rollback" >&2
    exit 1
  fi
  printf 'PublishEventsAdmissionFunction: %s\n' "$RESERVED"
fi
