import type {
  CommandAccepted,
  DirectoryEntry,
  DomainDetail,
  DomainStateAction,
  DomainStateResponse,
  DomainSummary,
  ListDomainsResponse,
  RegisterDomainRequest,
  UpdateDomainRequest,
} from '~/types/api'

/** Domain API endpoints (OAuth surface). */
export function useDomains() {
  const api = useApi()

  /** Server scopes visibility by caller (platform roles see all). */
  async function list(nextToken?: string): Promise<ListDomainsResponse> {
    return api.get<ListDomainsResponse>('/domains', { nextToken })
  }

  /**
   * Every page of `list`, for pickers that must offer all visible domains.
   * Yields page by page so a failed page leaves the earlier ones usable.
   */
  async function* pages(): AsyncGenerator<DomainSummary[]> {
    let nextToken: string | undefined
    do {
      const response = await list(nextToken)
      yield response.domains ?? []
      nextToken = response.nextToken ?? undefined
    } while (nextToken)
  }

  /** Names-only projection for pickers (any authenticated caller). */
  async function directory(): Promise<DirectoryEntry[]> {
    const response = await api.get<ListDomainsResponse>('/domains', { view: 'directory' })
    return (response.domains ?? []) as DirectoryEntry[]
  }

  return {
    list,
    pages,
    directory,
    describe: (name: string) => api.get<DomainDetail>(`/domains/${encodeURIComponent(name)}`),
    register: (body: RegisterDomainRequest) => api.post<CommandAccepted>('/domains', body),
    update: (name: string, body: UpdateDomainRequest) =>
      api.put<CommandAccepted>(`/domains/${encodeURIComponent(name)}`, body),
    setState: (name: string, action: DomainStateAction) =>
      api.post<DomainStateResponse>(`/domains/${encodeURIComponent(name)}/state`, { action }),
  }
}
