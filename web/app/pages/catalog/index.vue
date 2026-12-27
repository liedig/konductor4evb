<script setup lang="ts">
import { ApiError } from '~/composables/useApi'
import { useSessionStore } from '~/stores/session'
import type { SchemaSummary } from '~/types/api'

definePageMeta({ middleware: 'auth' })

const session = useSessionStore()
const domainsApi = useDomains()
const catalog = useCatalog()
const config = useKonductorConfig()
const toast = useToast()

const activeDomains = ref<string[]>([])
const loadedProducers = ref<string[]>([])
const consumerDomain = ref('')
const producerFilter = ref('')
const environmentFilter = ref('')

const schemas = ref<SchemaSummary[]>([])
const nextToken = ref<string | undefined>()
const pending = ref(true)
const errorMessage = ref('')
const domainsIncomplete = ref(false)

const toOptions = (values: string[]) => values.map(value => ({ value, label: value }))
const consumerOptions = computed(() => [
  ...(session.isPlatformRole ? [{ value: '', label: 'All domains' }] : []),
  ...toOptions(activeDomains.value),
])
// Any active domain can be a producer for platform roles. Teams only learn
// producers from the schemas they are entitled to, so theirs accumulate from
// loaded rows and must outlive the filter that narrows those rows.
const producerOptions = computed(() => [
  { value: '', label: 'All producers' },
  ...toOptions([...new Set([
    ...(session.isPlatformRole ? activeDomains.value : []),
    ...loadedProducers.value,
  ])].sort()),
])
const environmentOptions = computed(() => [
  { value: '', label: 'All environments' },
  ...toOptions(config.environments),
])

async function loadActiveDomains() {
  try {
    for await (const domains of domainsApi.pages()) {
      const names = domains.filter(domain => domain.status === 'ACTIVE').map(domain => domain.domainName)
      activeDomains.value = [...activeDomains.value, ...names].sort()
    }
  } catch {
    domainsIncomplete.value = true
  }
}

const needsConsumerDomain = computed(() => !session.isPlatformRole && activeDomains.value.length === 0)
// Teams get their default consumer domain once every domain page has loaded;
// a choice made before that would be overwritten.
const filtersDisabled = computed(() => !session.isPlatformRole && !consumerDomain.value)

const emptyState = computed(() => {
  if (producerFilter.value || environmentFilter.value) {
    return {
      title: 'No matching schemas',
      body: consumerDomain.value
        ? `${consumerDomain.value} is not entitled to any schema that matches these filters. Choose a different producer or environment, or ask the producer's team to grant access.`
        : 'No schemas match these filters. Choose a different producer or environment.',
    }
  }
  if (!session.isPlatformRole) {
    return {
      title: 'No schemas covered',
      body: 'This catalog lists schemas your consumer domain is entitled to. Ask the producer domain\'s team to grant access from their domain page.',
    }
  }
  if (consumerDomain.value) {
    return {
      title: 'No schemas covered',
      body: `None of the platform's schemas are covered by an entitlement for ${consumerDomain.value}. The producer's team or a platform admin can grant access from the producer's domain page.`,
    }
  }
  return {
    title: 'No schemas registered',
    body: 'Schemas appear here once a producer domain registers them.',
  }
})

// Requests can overlap (a filter change while a page is still in flight);
// only the latest request may write into the list, or stale responses
// duplicate rows.
let requestSeq = 0
// Counted rather than compared by name: after switching away and back,
// responses from the earlier visit may list producers since revoked.
let consumerVisit = 0

async function load(reset = true) {
  const seq = ++requestSeq
  const requestedVisit = consumerVisit
  pending.value = true
  errorMessage.value = ''
  if (reset) {
    schemas.value = []
    nextToken.value = undefined
  }
  try {
    const response = await catalog.listSchemas({
      consumerDomain: consumerDomain.value || undefined,
      producerDomain: producerFilter.value || undefined,
      environment: environmentFilter.value || undefined,
      nextToken: nextToken.value,
    })
    const items = response.items ?? []
    // A superseded response still names producers this consumer domain is
    // entitled to, which the narrower request that replaced it may not.
    if (requestedVisit === consumerVisit) {
      loadedProducers.value.push(...items.flatMap(item => item.producerDomain ?? []))
    }
    if (seq !== requestSeq) return
    schemas.value.push(...items)
    nextToken.value = response.nextToken
  } catch (error) {
    if (seq !== requestSeq) return
    const message = error instanceof ApiError ? error.message : 'Failed to load the catalog'
    if (reset) errorMessage.value = message
    else toast.error(message)
  } finally {
    if (seq === requestSeq) pending.value = false
  }
}

onMounted(async () => {
  const domainsLoaded = loadActiveDomains()
  // Platform roles start on the unscoped listing, so their first page does
  // not wait for the domain pages. Teams need a consumer domain first.
  if (!session.isPlatformRole) {
    await domainsLoaded
    consumerDomain.value = activeDomains.value[0] ?? ''
  }
  // Without an active owned domain there is no consumer perspective and the
  // unscoped listing is platform-only — skip the request entirely. The watches
  // register only now: the default consumer domain assigned above must not
  // fire a second, overlapping load.
  if (needsConsumerDomain.value) {
    pending.value = false
    return
  }
  load()
  watch(consumerDomain, () => {
    consumerVisit += 1
    if (session.isPlatformRole) return
    loadedProducers.value = []
    producerFilter.value = ''
  })
  watch([consumerDomain, producerFilter, environmentFilter], () => load())
})

function detailHref(schema: SchemaSummary) {
  const query = consumerDomain.value ? `?consumer=${encodeURIComponent(consumerDomain.value)}` : ''
  return `/catalog/${encodeURIComponent(schema.producerDomain ?? '')}/${encodeURIComponent(schema.schemaName ?? '')}${query}`
}
</script>

<template>
  <div class="flex flex-col gap-6">
    <header>
      <h1 class="text-2xl font-semibold">Catalog</h1>
      <p class="mt-1 text-sm text-muted">
        {{ session.isPlatformRole
          ? 'Every schema on the platform. Choose a consumer domain to see only what it is entitled to.'
          : 'Schemas your domains are entitled to consume.' }}
      </p>
    </header>

    <div class="grid grid-cols-1 gap-3 sm:grid-cols-3">
      <NxSelect
        v-model="consumerDomain"
        label="Consumer domain"
        :placeholder="session.isPlatformRole ? undefined : 'Select a consumer domain'"
        :options="consumerOptions"
        :disabled="filtersDisabled"
      />
      <NxSelect
        v-model="producerFilter"
        label="Producer"
        :options="producerOptions"
        :disabled="filtersDisabled"
      />
      <NxSelect
        v-model="environmentFilter"
        label="Environment"
        :options="environmentOptions"
        :disabled="filtersDisabled"
      />
    </div>

    <p v-if="domainsIncomplete" role="alert" class="text-sm text-danger">
      Not all domains could be loaded. Refresh to try again.
    </p>

    <p v-if="errorMessage" role="alert" class="text-sm text-danger">{{ errorMessage }}</p>

    <NxEmptyState
      v-if="!pending && needsConsumerDomain && !domainsIncomplete"
      title="No active domains"
      body="The catalog shows what one of your active domains may consume. Once a domain you requested is approved and active, select it here to browse entitled schemas."
    />

    <NxEmptyState
      v-else-if="!pending && !errorMessage && !needsConsumerDomain && schemas.length === 0"
      :title="emptyState.title"
      :body="emptyState.body"
    />

    <div v-else class="flex flex-col gap-3">
      <NuxtLink
        v-for="schema in schemas"
        :key="schema.schemaName"
        :to="detailHref(schema)"
        class="rounded-xl border border-border bg-surface p-4 shadow-sm transition-colors hover:border-border-strong"
      >
        <div class="flex items-center justify-between gap-4">
          <div class="min-w-0">
            <p class="truncate font-mono text-sm font-medium">{{ schema.schemaName }}</p>
            <p class="mt-0.5 text-sm text-muted">producer: {{ schema.producerDomain }}</p>
          </div>
          <div class="flex shrink-0 gap-2">
            <NxBadge v-for="(version, env) in schema.latestVersions" :key="env" tone="neutral">
              {{ env }} v{{ version }}
            </NxBadge>
          </div>
        </div>
      </NuxtLink>
      <div v-if="nextToken" class="flex justify-center">
        <NxButton variant="ghost" :loading="pending" @click="load(false)">Load more</NxButton>
      </div>
      <p v-if="pending && schemas.length === 0" class="text-sm text-muted">Loading…</p>
    </div>
  </div>
</template>
