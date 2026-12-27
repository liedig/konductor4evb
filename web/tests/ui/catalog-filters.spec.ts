import type { Page } from '@playwright/test'

import { DOMAINS, SCHEMAS, installApi, signIn } from './api'
import { expect, test } from './fixtures'

/**
 * Catalog filters (`/catalog`). The schema mock applies the same filters as
 * the deployed list-schemas route (consumer entitlements, producer,
 * environment) and pages two rows at a time, so options that depend on the
 * loaded rows would show up as missing choices.
 */

const PAGE_SIZE = 2
const SERVER_ERROR = { code: 'InternalServerException', message: 'Internal server error' }

const ENTITLED: Record<string, string[]> = {
  billing: ['acme-orders@OrderNotification', 'acme-shipping@ParcelScanned'],
  orders: ['acme-loyalty@MemberUpdated'],
  loyalty: [],
}

const domain = (domainName: string, status = 'ACTIVE') => ({ ...DOMAINS[0], domainName, status })

async function installCatalog(page: Page) {
  await installApi(page)
  await page.route('**/api/dev/domains**', async (route) => {
    const nextToken = new URL(route.request().url()).searchParams.get('nextToken')
    await route.fulfill({
      json: nextToken
        ? { domains: [domain('shipping'), domain('loyalty'), domain('retired', 'INACTIVE')], nextToken: null }
        : { domains: [domain('orders'), domain('billing')], nextToken: 'domains-2' },
    })
  })
  await page.route('**/api/dev/schemas**', async (route) => {
    const query = new URL(route.request().url()).searchParams
    const consumer = query.get('consumerDomain')
    const producer = query.get('domain')
    const environment = query.get('environment')
    const offset = Number(query.get('nextToken') ?? 0)
    const matches = SCHEMAS
      .filter(schema => !consumer || ENTITLED[consumer]?.includes(schema.schemaName))
      .filter(schema => !producer || schema.producerDomain === producer)
      .filter(schema => !environment || environment in schema.latestVersions)
      .map(schema => environment
        ? { ...schema, latestVersions: { [environment]: schema.latestVersions[environment] } }
        : schema)
    await route.fulfill({
      json: {
        items: matches.slice(offset, offset + PAGE_SIZE),
        nextToken: matches.length > offset + PAGE_SIZE ? String(offset + PAGE_SIZE) : null,
      },
    })
  })
}

/** Fails `/domains` from the given page on, leaving earlier pages readable. */
async function failDomains(page: Page, from: 'first' | 'second') {
  await page.route('**/api/dev/domains**', async (route) => {
    const isFirstPage = !new URL(route.request().url()).searchParams.has('nextToken')
    if (from === 'second' && isFirstPage) return route.fallback()
    await route.fulfill({ status: 500, json: SERVER_ERROR })
  })
}

async function holdRoute(page: Page, url: string) {
  let release = () => {}
  const held = new Promise<void>((resolve) => {
    release = resolve
  })
  await page.route(url, async (route) => {
    await held
    await route.fallback()
  })
  return release
}

const DOMAINS_FAILED = 'Not all domains could be loaded. Refresh to try again.'
const rows = (page: Page) => page.getByRole('link', { name: /producer:/ })
const options = (page: Page, label: string) => page.getByLabel(label, { exact: true }).getByRole('option')

test.beforeEach(async ({ page }) => {
  await page.setViewportSize({ width: 1280, height: 800 })
  await installCatalog(page)
})

test.describe('platform roles', () => {
  for (const role of ['platform-admin', 'platform-auditor']) {
    test(`${role} narrows to a consumer domain and returns to all domains`, async ({ page }) => {
      await signIn(page, [role])
      await page.goto('/catalog')
      const consumer = page.getByLabel('Consumer domain')
      await expect(consumer).toHaveValue('')
      await expect(rows(page)).toHaveCount(2)
      await expect(page.getByRole('button', { name: 'Load more' })).toBeVisible()

      await consumer.selectOption('billing')
      await expect(rows(page)).toHaveText([/OrderNotification/, /ParcelScanned/])

      await consumer.selectOption({ label: 'All domains' })
      await expect(rows(page)).toHaveText([/OrderNotification/, /InvoiceIssued/])
    })
  }

  test('every active domain is selectable, including later domain pages', async ({ page }) => {
    await signIn(page, ['platform-admin'])
    await page.goto('/catalog')

    await expect(options(page, 'Consumer domain')).toHaveText(['All domains', 'billing', 'loyalty', 'orders', 'shipping'])
    await expect(options(page, 'Producer')).toHaveText(['All producers', 'billing', 'loyalty', 'orders', 'shipping'])
  })

  test('selecting a producer keeps the other producers selectable', async ({ page }) => {
    await signIn(page, ['platform-admin'])
    await page.goto('/catalog')
    const producer = page.getByLabel('Producer')

    await producer.selectOption('shipping')
    await expect(rows(page)).toHaveText([/ParcelScanned/])

    await producer.selectOption('loyalty')
    await expect(rows(page)).toHaveText([/MemberUpdated/])
  })

  test('a consumer domain without entitlements explains the empty list', async ({ page }) => {
    await signIn(page, ['platform-admin'])
    await page.goto('/catalog')
    await page.getByLabel('Consumer domain').selectOption('loyalty')

    await expect(page.getByText('No schemas covered')).toBeVisible()
    await expect(page.getByText('covered by an entitlement for loyalty')).toBeVisible()
  })

  test('filters combine, and a combination without matches says so', async ({ page }) => {
    await signIn(page, ['platform-admin'])
    await page.goto('/catalog')
    await page.getByLabel('Consumer domain').selectOption('billing')
    await page.getByLabel('Producer').selectOption('loyalty')

    await expect(page.getByText('No matching schemas')).toBeVisible()

    await page.getByLabel('Producer').selectOption('shipping')
    await expect(rows(page)).toHaveText([/ParcelScanned/])
  })

  test('a filter chosen while the first page is loading still applies', async ({ page }) => {
    await signIn(page, ['platform-admin'])
    const release = await holdRoute(page, '**/api/dev/schemas')
    await page.goto('/catalog')
    await expect(options(page, 'Consumer domain')).toHaveCount(5)

    await page.getByLabel('Consumer domain').selectOption('billing')
    await expect(rows(page)).toHaveText([/OrderNotification/, /ParcelScanned/])

    const staleResponse = page.waitForResponse(response => response.url().endsWith('/api/dev/schemas'))
    release()
    await staleResponse
    await expect(rows(page)).toHaveText([/OrderNotification/, /ParcelScanned/])
  })

  test('the first page of schemas does not wait for the domain list', async ({ page }) => {
    await signIn(page, ['platform-admin'])
    const release = await holdRoute(page, '**/api/dev/domains**')
    await page.goto('/catalog')

    await expect(rows(page)).toHaveCount(2)
    await expect(options(page, 'Consumer domain')).toHaveText(['All domains'])

    release()
    await expect(options(page, 'Consumer domain')).toHaveCount(5)
  })

  test('a consumer domain without entitlements is named even when a producer is selected', async ({ page }) => {
    await signIn(page, ['platform-admin'])
    await page.goto('/catalog')
    await page.getByLabel('Producer').selectOption('orders')
    await page.getByLabel('Consumer domain').selectOption('loyalty')

    await expect(page.getByText('No matching schemas')).toBeVisible()
    await expect(page.getByText('loyalty is not entitled to any schema that matches these filters')).toBeVisible()
  })

  test('a failed domain page keeps the loaded domains and reports the gap', async ({ page }) => {
    await signIn(page, ['platform-admin'])
    await failDomains(page, 'second')
    await page.goto('/catalog')

    await expect(page.getByRole('alert')).toHaveText(DOMAINS_FAILED)
    await expect(options(page, 'Consumer domain')).toHaveText(['All domains', 'billing', 'orders'])
    await expect(rows(page)).toHaveCount(2)
  })

  test('a failed next page keeps the loaded schemas and can be retried', async ({ page }) => {
    await signIn(page, ['platform-admin'])
    await page.goto('/catalog')
    await expect(rows(page)).toHaveCount(2)
    let failing = true
    await page.route('**/api/dev/schemas?**', route => failing
      ? route.fulfill({ status: 500, json: SERVER_ERROR })
      : route.fallback())
    const loadMore = page.getByRole('button', { name: 'Load more' })

    await loadMore.click()
    await expect(page.getByText(SERVER_ERROR.message, { exact: true })).toBeVisible()
    await expect(page.getByRole('alert')).toHaveCount(0)
    await expect(rows(page)).toHaveCount(2)

    failing = false
    await loadMore.click()
    await expect(rows(page)).toHaveCount(4)
  })

  test('loading the next page shows progress on the button only', async ({ page }) => {
    await signIn(page, ['platform-admin'])
    await page.goto('/catalog')
    await expect(rows(page)).toHaveCount(2)
    const release = await holdRoute(page, '**/api/dev/schemas?**')

    await page.getByRole('button', { name: 'Load more' }).click()
    await expect(page.getByRole('button', { name: 'Load more' })).toBeDisabled()
    await expect(page.getByText('Loading…')).toBeHidden()

    release()
    await expect(rows(page)).toHaveCount(4)
  })

  test('a failed first page reports the error without an empty-list explanation', async ({ page }) => {
    await signIn(page, ['platform-admin'])
    await page.route('**/api/dev/schemas**', route =>
      route.fulfill({ status: 500, json: SERVER_ERROR }))
    await page.goto('/catalog')

    await expect(page.getByRole('alert')).toHaveText(SERVER_ERROR.message)
    await expect(page.getByText('No schemas registered')).toBeHidden()
  })

  test('a platform without schemas says so', async ({ page }) => {
    await signIn(page, ['platform-admin'])
    await page.route('**/api/dev/schemas**', route => route.fulfill({ json: { items: [], nextToken: null } }))
    await page.goto('/catalog')

    await expect(page.getByText('No schemas registered')).toBeVisible()
  })
})

test('environments come from the configured pipeline and stay selectable', async ({ page }) => {
  await signIn(page, ['platform-admin'])
  await page.goto('/catalog')
  const environment = page.getByLabel('Environment')
  await expect(options(page, 'Environment')).toHaveText(['All environments', 'dev', 'staging', 'prod'])

  await environment.selectOption('dev')
  await expect(rows(page)).toHaveText([/OrderNotification/])
  await expect(options(page, 'Environment')).toHaveText(['All environments', 'dev', 'staging', 'prod'])
})

test.describe('team members', () => {
  test('start on their first active domain without an all-domains choice', async ({ page }) => {
    await signIn(page, ['team-orders'], 'member@example.com')
    await page.goto('/catalog')

    await expect(page.getByLabel('Consumer domain')).toHaveValue('billing')
    await expect(options(page, 'Consumer domain').filter({ hasText: 'All domains' })).toHaveCount(0)
    await expect(rows(page)).toHaveText([/OrderNotification/, /ParcelScanned/])
  })

  test('keep every covered producer selectable and reset it with the consumer domain', async ({ page }) => {
    await signIn(page, ['team-orders'], 'member@example.com')
    await page.goto('/catalog')
    const producer = page.getByLabel('Producer')
    await expect(options(page, 'Producer')).toHaveText(['All producers', 'orders', 'shipping'])

    await producer.selectOption('orders')
    await expect(rows(page)).toHaveText([/OrderNotification/])
    await producer.selectOption('shipping')
    await expect(rows(page)).toHaveText([/ParcelScanned/])

    await page.getByLabel('Consumer domain').selectOption('orders')
    await expect(rows(page)).toHaveText([/MemberUpdated/])
    await expect(producer).toHaveValue('')
    await expect(options(page, 'Producer')).toHaveText(['All producers', 'loyalty'])
  })

  test('changing the consumer domain sends one request without the old producer', async ({ page }) => {
    await signIn(page, ['team-orders'], 'member@example.com')
    await page.goto('/catalog')
    await page.getByLabel('Producer').selectOption('orders')
    await expect(rows(page)).toHaveText([/OrderNotification/])

    const queries: string[] = []
    page.on('request', (request) => {
      const url = new URL(request.url())
      if (url.pathname === '/api/dev/schemas') queries.push(url.search)
    })
    await page.getByLabel('Consumer domain').selectOption('orders')
    await expect(rows(page)).toHaveText([/MemberUpdated/])
    await page.waitForLoadState('networkidle')

    expect(queries).toEqual(['?consumerDomain=orders'])
  })

  test('a consumer domain without coverage explains the empty list, with or without filters', async ({ page }) => {
    await signIn(page, ['team-orders'], 'member@example.com')
    await page.goto('/catalog')
    await page.getByLabel('Consumer domain').selectOption('loyalty')
    await expect(page.getByText('No schemas covered')).toBeVisible()

    await page.getByLabel('Environment').selectOption('prod')
    await expect(page.getByText('loyalty is not entitled to any schema that matches these filters')).toBeVisible()
  })

  test('waiting for the domain list is not reported as having no domains', async ({ page }) => {
    await signIn(page, ['team-orders'], 'member@example.com')
    const release = await holdRoute(page, '**/api/dev/domains**')
    await page.goto('/catalog')

    await expect(page.getByText('Loading…')).toBeVisible()
    await expect(page.getByText('No active domains')).toBeHidden()

    release()
    await expect(rows(page)).toHaveCount(2)
  })

  test('filters stay disabled until the whole domain list has loaded', async ({ page }) => {
    await signIn(page, ['team-orders'], 'member@example.com')
    const release = await holdRoute(page, '**/api/dev/domains?nextToken=**')
    await page.goto('/catalog')
    const consumer = page.getByLabel('Consumer domain')
    await expect(options(page, 'Consumer domain').filter({ hasText: 'orders' })).toHaveCount(1)
    await expect(consumer).toBeDisabled()

    release()
    await expect(consumer).toBeEnabled()
    await expect(consumer).toHaveValue('billing')
    await expect(rows(page)).toHaveCount(2)
  })

  test('an environment chosen during the first load keeps every covered producer selectable', async ({ page }) => {
    await signIn(page, ['team-orders'], 'member@example.com')
    const release = await holdRoute(page, '**/api/dev/schemas?consumerDomain=billing')
    await page.goto('/catalog')
    await page.getByLabel('Environment').selectOption('dev')
    await expect(rows(page)).toHaveText([/OrderNotification/])

    release()
    await expect(options(page, 'Producer')).toHaveText(['All producers', 'orders', 'shipping'])
    await expect(rows(page)).toHaveText([/OrderNotification/])
  })

  test('a response from an earlier visit to a consumer domain cannot restore a revoked producer', async ({ page }) => {
    await signIn(page, ['team-orders'], 'member@example.com')
    let release = () => {}
    const held = new Promise<void>((resolve) => {
      release = resolve
    })
    let billingRequests = 0
    await page.route('**/api/dev/schemas?consumerDomain=billing', async (route) => {
      billingRequests += 1
      if (billingRequests === 1) {
        await held
        return route.fallback()
      }
      await route.fulfill({ json: { items: [SCHEMAS[0]], nextToken: null } })
    })
    await page.goto('/catalog')
    const consumer = page.getByLabel('Consumer domain')
    await consumer.selectOption('orders')
    await expect(rows(page)).toHaveText([/MemberUpdated/])
    await consumer.selectOption('billing')
    await expect(options(page, 'Producer')).toHaveText(['All producers', 'orders'])

    const earlier = page.waitForResponse('**/api/dev/schemas?consumerDomain=billing')
    release()
    await (await earlier).finished()
    await page.evaluate(() => new Promise(resolve => setTimeout(resolve, 100)))

    await expect(options(page, 'Producer')).toHaveText(['All producers', 'orders'])
    await expect(rows(page)).toHaveText([/OrderNotification/])
  })

  test('a failed later domain page still opens the catalog', async ({ page }) => {
    await signIn(page, ['team-orders'], 'member@example.com')
    await failDomains(page, 'second')
    await page.goto('/catalog')

    await expect(page.getByRole('alert')).toHaveText(DOMAINS_FAILED)
    await expect(page.getByLabel('Consumer domain')).toHaveValue('billing')
    await expect(rows(page)).toHaveText([/OrderNotification/, /ParcelScanned/])
  })

  test('a failed domain list is not reported as having no domains', async ({ page }) => {
    await signIn(page, ['team-orders'], 'member@example.com')
    await failDomains(page, 'first')
    await page.goto('/catalog')

    await expect(page.getByRole('alert')).toHaveText(DOMAINS_FAILED)
    await expect(page.getByText('No active domains')).toBeHidden()
    await expect(page.getByText('No schemas covered')).toBeHidden()
  })

  test('a team without an active domain is told so', async ({ page }) => {
    await signIn(page, ['team-orders'], 'member@example.com')
    await page.route('**/api/dev/domains**', route =>
      route.fulfill({ json: { domains: [domain('retired', 'INACTIVE')], nextToken: null } }))
    await page.goto('/catalog')

    await expect(page.getByText('No active domains')).toBeVisible()
    for (const label of ['Consumer domain', 'Producer', 'Environment']) {
      await expect(page.getByLabel(label)).toBeDisabled()
    }
  })
})
