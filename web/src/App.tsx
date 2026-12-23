import React, { Suspense, lazy, useState, useEffect, useRef, useCallback } from 'react'
import { createPortal } from 'react-dom'
import { Sidebar, TabType } from './components/Sidebar'
import { SetupTour } from './components/SetupTour'
import { AgentSyncNotice } from './components/AgentSyncNotice'
import { api } from './api'
import { useTranslation } from 'react-i18next'
import { Check, AlertCircle, Info } from 'lucide-react'

// Route-level code splitting: each tab is its own chunk, loaded on first visit.
// The menu only ever renders one tab at a time, so this keeps the startup
// script (and the JS heap it occupies in the webview) to the shell plus the
// current page instead of every page in the app.
const OverviewPage = lazy(() => import('./pages/Overview').then((m) => ({ default: m.OverviewPage })))
const ProvidersPage = lazy(() => import('./pages/Providers').then((m) => ({ default: m.ProvidersPage })))
const ModelsPage = lazy(() => import('./pages/Models').then((m) => ({ default: m.ModelsPage })))
const RoutesPage = lazy(() => import('./pages/Routes').then((m) => ({ default: m.RoutesPage })))
const AgentsPage = lazy(() => import('./pages/Agents').then((m) => ({ default: m.AgentsPage })))
const LogsPage = lazy(() => import('./pages/Logs').then((m) => ({ default: m.LogsPage })))
const PlaygroundPage = lazy(() => import('./pages/Playground').then((m) => ({ default: m.PlaygroundPage })))
const SettingsPage = lazy(() => import('./pages/Settings').then((m) => ({ default: m.SettingsPage })))
const McpLibraryPanel = lazy(() => import('./components/McpLibraryPanel').then((m) => ({ default: m.McpLibraryPanel })))
const SkillsPanel = lazy(() => import('./components/SkillsPanel').then((m) => ({ default: m.SkillsPanel })))

const TabFallback: React.FC = () => (
  <div className="flex items-center justify-center py-16 text-xs text-label-slate-400">
    <span className="w-4 h-4 mr-2 rounded-full border-2 border-label-slate-300 border-t-transparent animate-spin" />
  </div>
)

export const App: React.FC = () => {
  const { t } = useTranslation()
  const [currentTab, setCurrentTab] = useState<TabType>('overview')
  const [playgroundModel, setPlaygroundModel] = useState<string>('')
  const [playgroundProvider, setPlaygroundProvider] = useState<string>('')
  const [playgroundApiTab, setPlaygroundApiTab] = useState<'chat' | 'responses' | 'image' | 'audio' | 'video' | 'mcp' | 'models' | ''>('')
  const [playgroundAudioSubMode, setPlaygroundAudioSubMode] = useState<'tts' | 'stt' | 'music' | ''>('')
  const [selectedProviderId, setSelectedProviderId] = useState<string>('')
  const handleInitialSelectionConsumed = useCallback(() => setSelectedProviderId(''), [])
  const [providerOpenAddNonce, setProviderOpenAddNonce] = useState<number>(0)
  const [providerOpenEditNonce, setProviderOpenEditNonce] = useState<number>(0)
  const [logsProviderId, setLogsProviderId] = useState<string>('all')
  const [defaultModel, setDefaultModel] = useState<string>('auto')
  const [appVersion, setAppVersion] = useState<string>('')
  const [gatewayPaused, setGatewayPaused] = useState<boolean>(false)
  const [refreshNonce, setRefreshNonce] = useState<number>(0)
  const [autoVerifyingIds, setAutoVerifyingIds] = useState<string[]>([])
  const autoVerifyingSetRef = useRef<Set<string>>(new Set())
  const [settingsSection, setSettingsSection] = useState<string>('')
  const [toastMsg, setToastMsg] = useState<{ text: string; type: 'success' | 'info' | 'error' } | null>(null)
  const toastTimerRef = useRef<number | null>(null)
  const upgradedToastShownRef = useRef<string>('')

  const showToast = useCallback((text: string, type: 'success' | 'info' | 'error' = 'success') => {
    if (toastTimerRef.current !== null) {
      window.clearTimeout(toastTimerRef.current)
    }
    setToastMsg({ text, type })
    toastTimerRef.current = window.setTimeout(() => {
      setToastMsg(null)
      toastTimerRef.current = null
    }, 3000)
  }, [])

  useEffect(() => {
    return () => {
      if (toastTimerRef.current !== null) {
        window.clearTimeout(toastTimerRef.current)
      }
    }
  }, [])

  const loadGlobalData = useCallback(async (opts?: { light?: boolean }) => {
    try {
      const [cfgRes, statsRes] = await Promise.all([
        // The periodic refresh only needs live status, not the full (and
        // potentially multi-hundred-KB) config payload; config is refreshed
        // on focus and after every save/import action.
        opts?.light ? Promise.resolve(null) : api.getConfig().catch(() => null),
        api.getStats().catch(() => null),
      ])

      if (cfgRes?.config) {
        // Only the default model is kept in App state: pages that need the full
        // config fetch it themselves, so holding a second copy here would just
        // double the (multi-hundred-KB) parsed config in the JS heap.
        if (cfgRes.config.default_model) {
          setDefaultModel(cfgRes.config.default_model)
        }
      }
      if (cfgRes?.version) {
        setAppVersion(cfgRes.version)
      }
      if (cfgRes?.upgraded_from && cfgRes?.version) {
        const upgradeKey = `${cfgRes.upgraded_from}->${cfgRes.version}`
        let alreadyShown = upgradedToastShownRef.current === upgradeKey
        if (!alreadyShown) {
          try {
            alreadyShown = sessionStorage.getItem('lapwing.upgradedToastKey') === upgradeKey
          } catch {
            // sessionStorage unavailable: fall back to ref guard
          }
        }
        if (!alreadyShown) {
          upgradedToastShownRef.current = upgradeKey
          try {
            sessionStorage.setItem('lapwing.upgradedToastKey', upgradeKey)
          } catch {
            // ignore storage errors
          }
          const fmtVer = (v: string) => `v${v.replace(/^v/i, '')}`
          showToast(
            t('update_banner.upgraded_toast', {
              from: fmtVer(cfgRes.upgraded_from),
              to: fmtVer(cfgRes.version),
            }),
            'success'
          )
        }
      }

      if (statsRes && typeof statsRes.paused === 'boolean') {
        setGatewayPaused(statsRes.paused)
      }
    } catch (e) {
      console.error('Failed to load gateway config:', e)
    }
  }, [showToast, t])

  const lastFocusRefreshRef = useRef<number>(0)

  useEffect(() => {
    void loadGlobalData()
    const timer = setInterval(() => {
      if (document.visibilityState === 'visible') {
        void loadGlobalData({ light: true })
      }
    }, 30000)
    const onFocus = () => {
      const now = Date.now()
      if (now - lastFocusRefreshRef.current >= 3000) {
        lastFocusRefreshRef.current = now
        void loadGlobalData()
        setRefreshNonce((n) => n + 1)
      }
    }
    window.addEventListener('focus', onFocus)
    return () => {
      clearInterval(timer)
      window.removeEventListener('focus', onFocus)
    }
  }, [loadGlobalData])

  // Global shortcuts: Cmd/Ctrl+, opens Settings; Cmd/Ctrl+1-7 switches tabs; Cmd/Ctrl+K focuses search.
  useEffect(() => {
    const openSettings = () => {
      if (!document.querySelector('dialog[open], [aria-modal="true"]')) setCurrentTab('settings')
    }
    const tabOrder: TabType[] = ['overview', 'providers', 'models', 'routes', 'agents', 'mcp', 'skills', 'logs', 'playground', 'settings']
    const onKeyDown = (e: KeyboardEvent) => {
      const mod = e.metaKey || e.ctrlKey
      if (!mod || e.altKey || e.shiftKey) return

      if (document.querySelector('dialog[open], [aria-modal="true"]')) {
        if (e.key === ',' || e.key.toLowerCase() === 'k' || /^[1-9]$/.test(e.key)) e.preventDefault()
        return
      }

      if (e.key === ',') {
        e.preventDefault()
        openSettings()
        return
      }

      if (e.key.toLowerCase() === 'k') {
        const searchEl = document.querySelector<HTMLInputElement>(
          'input[data-search-input="true"], input[type="search"]'
        )
        if (searchEl) {
          e.preventDefault()
          searchEl.focus()
          searchEl.select()
        }
        return
      }

      const idx = Number(e.key) - 1
      if (idx >= 0 && idx < tabOrder.length) {
        const activeTag = (document.activeElement?.tagName || '').toLowerCase()
        if (activeTag === 'input' || activeTag === 'textarea') return
        e.preventDefault()
        const nextTab = tabOrder[idx]
        if (nextTab === 'logs') {
          setLogsProviderId('all')
        }
        if (nextTab === 'playground') {
          setPlaygroundModel('')
          setPlaygroundProvider('')
          setPlaygroundApiTab('')
          setPlaygroundAudioSubMode('')
        }
        setCurrentTab(nextTab)
      }
    }
    window.addEventListener('keydown', onKeyDown)
    window.addEventListener('lapwing:settings', openSettings)
    return () => {
      window.removeEventListener('keydown', onKeyDown)
      window.removeEventListener('lapwing:settings', openSettings)
    }
  }, [])

  // Fetch latest config before saving default_model to avoid overwriting newly added providers.
  const handleSetDefaultModel = async (modelId: string) => {
    try {
      const cfgRes = await api.getConfig()
      const latestCfg = cfgRes?.config
      if (!latestCfg) {
        throw new Error(t('common.err_read_config'))
      }
      const updated = { ...latestCfg, default_model: modelId }
      await api.saveConfig(updated)
      setDefaultModel(modelId)
      showToast(
        t('models.set_default_success', { model: modelId }),
        'success'
      )
    } catch (err: any) {
      showToast(err.message || t('models.err_set_default'), 'error')
      throw err
    }
  }

  const autoVerifyImportedProviders = useCallback(async (preferredNames?: string[]) => {
    try {
      const cfgRes = await api.getConfig().catch(() => null)
      const cfg = cfgRes?.config
      if (!cfg?.providers?.length) return
      const activeSet =
        cfg.active_providers == null
          ? null
          : new Set(cfg.active_providers.map((n) => n.toLowerCase()))
      const preferredSet = preferredNames?.length
        ? new Set(preferredNames.map((n) => n.toLowerCase()))
        : null
      const candidates = cfg.providers
        .filter((p) => {
          const lower = p.name.toLowerCase()
          if (autoVerifyingSetRef.current.has(lower)) return false
          if (activeSet && !activeSet.has(lower)) return false
          if (preferredSet && !preferredSet.has(lower)) return false
          const hasCreds = Boolean((p.api_key || '').trim() || (p.credentials_json || '').trim())
          if (!hasCreds) return false
          const pType = (p.type || '').toLowerCase()
          if (pType === 'fal' || pType === 'fal_ai' || pType === 'kie' || pType === 'kie_ai' || pType === 'replicate') {
            return false
          }
          if (!p.models?.length) return true
          const hasVerified = p.models.some((m) => {
            const st = p.model_status?.[m]
            return Boolean(st && st.available === true && !st.disabled)
          })
          return !hasVerified
        })
      if (candidates.length === 0) return

      for (const p of candidates) {
        autoVerifyingSetRef.current.add(p.name.toLowerCase())
      }
      setAutoVerifyingIds(Array.from(autoVerifyingSetRef.current))

      const CONCURRENCY = 3
      let cursor = 0
      const runWorker = async () => {
        while (cursor < candidates.length) {
          const prov = candidates[cursor++]
          try {
            let hasModels = Boolean(prov.models?.length)
            if (!hasModels) {
              const fetched = await api
                .fetchProviderModels({
                  name: prov.name,
                  type: prov.type,
                  base_url: prov.base_url,
                  api_key: prov.api_key,
                })
                .catch(() => null)
              if (fetched?.models?.length) {
                const dedupedModels = Array.from(new Set(fetched.models.map((m) => m.trim()).filter(Boolean)))
                if (dedupedModels.length > 0) {
                  const allowedSet = new Set(dedupedModels)
                  const keptStatus: NonNullable<typeof prov.model_status> = {}
                  if (prov.model_status) {
                    Object.entries(prov.model_status).forEach(([m, st]) => {
                      if (allowedSet.has(m)) keptStatus[m] = st
                    })
                  }
                  const fetchedAt = fetched.fetched_at && fetched.fetched_at > 0 ? fetched.fetched_at : undefined
                  await api
                    .saveProviderModelsStatus({
                      provider: prov.name,
                      models: dedupedModels,
                      model_status: keptStatus,
                      ...(fetchedAt ? { models_fetched_at: fetchedAt } : {}),
                    })
                    .catch(() => null)
                  hasModels = true
                }
              }
            }
            if (hasModels) {
              await api.testProvider(prov.name).catch(() => null)
            }
          } finally {
            autoVerifyingSetRef.current.delete(prov.name.toLowerCase())
            setAutoVerifyingIds(Array.from(autoVerifyingSetRef.current))
            setRefreshNonce((n) => n + 1)
          }
        }
      }
      await Promise.all(
        Array.from({ length: Math.min(CONCURRENCY, candidates.length) }, () => runWorker())
      )
      await loadGlobalData()
      setRefreshNonce((n) => n + 1)
    } catch {
      // ignore non-fatal probe errors after import
    }
  }, [loadGlobalData])

  const navigateToTab = useCallback((tab: string, extra?: any) => {
    if (tab === 'playground') {
      setPlaygroundProvider(extra?.provider || '')
      setPlaygroundModel(extra?.model || '')
      setPlaygroundApiTab(extra?.apiTab || '')
      setPlaygroundAudioSubMode(extra?.audioSubMode || '')
    }
    if (tab === 'agents' && extra?.subTab === 'mcp') {
      setCurrentTab('mcp')
      return
    }
    if (extra?.selectedId) {
      setSelectedProviderId(extra.selectedId)
    }
    if (tab === 'providers' && extra?.action === 'add') {
      setProviderOpenAddNonce((n) => n + 1)
    }
    if (tab === 'providers' && extra?.action === 'edit') {
      setProviderOpenEditNonce((n) => n + 1)
    }
    if (tab === 'logs') {
      setLogsProviderId(extra?.provider || 'all')
    }
    if (tab === 'settings' && extra?.section) {
      setSettingsSection(extra.section)
    }
    setCurrentTab(tab as TabType)
  }, [])

  return (
    <div className="flex h-screen bg-canvas text-label-slate-800 antialiased overflow-hidden font-sans">
      <SetupTour currentTab={currentTab} onBackToOverview={() => setCurrentTab('overview')} />
      <AgentSyncNotice
        onOpenAgents={() => setCurrentTab('agents')}
        onNotify={showToast}
      />
      {toastMsg && createPortal(
        <div role={toastMsg.type === 'error' ? 'alert' : 'status'}
          className={`fixed top-4 left-1/2 -translate-x-1/2 z-[9999] max-w-lg w-auto pointer-events-none flex items-center gap-2 px-4 py-2.5 rounded-xl shadow-lg border text-xs font-semibold backdrop-blur-md animate-in fade-in slide-in-from-top-2 duration-200 ${
            toastMsg.type === 'error'
              ? 'bg-rose-50/95 border-rose-200 text-label-rose-800'
              : toastMsg.type === 'info'
              ? 'bg-amber-50/95 border-amber-200 text-label-amber-800'
              : 'bg-emerald-50/95 border-emerald-200 text-label-emerald-800'
          }`}
        >
          {toastMsg.type === 'error' ? (
            <AlertCircle className="w-4 h-4 text-label-rose-600 shrink-0" />
          ) : toastMsg.type === 'info' ? (
            <Info className="w-4 h-4 text-label-amber-600 shrink-0" />
          ) : (
            <Check className="w-4 h-4 text-label-emerald-600 shrink-0" />
          )}
          <span>{toastMsg.text}</span>
        </div>,
        Array.from(document.querySelectorAll('dialog[open]')).pop() || document.body
      )}

      <Sidebar
        currentTab={currentTab}
        onSelectTab={(tab) => {
          if (tab === 'logs') {
            setLogsProviderId('all')
          }
          if (tab === 'playground') {
            setPlaygroundModel('')
            setPlaygroundProvider('')
            setPlaygroundApiTab('')
            setPlaygroundAudioSubMode('')
          }
          setCurrentTab(tab)
        }}
        status={gatewayPaused ? 'degraded' : 'online'}
        paused={gatewayPaused}
        version={appVersion}
        onOpenAbout={() => {
          setSettingsSection('about')
          setCurrentTab('settings')
        }}
      />

      <main className="flex-1 overflow-y-auto p-4 md:p-5 min-w-0 bg-canvas">
        <div className="w-full">
          <Suspense fallback={<TabFallback />}>
          {currentTab === 'overview' && (
            <OverviewPage
              onStatusChange={(paused) => setGatewayPaused(paused)}
              refreshNonce={refreshNonce}
              onNavigateTab={navigateToTab}
            />
          )}
          {currentTab === 'providers' && (
            <ProvidersPage
              initialSelectedId={selectedProviderId}
              onInitialSelectionConsumed={handleInitialSelectionConsumed}
              openAddNonce={providerOpenAddNonce}
              onAddNonceConsumed={() => setProviderOpenAddNonce(0)}
              openEditNonce={providerOpenEditNonce}
              onEditNonceConsumed={() => setProviderOpenEditNonce(0)}
              refreshNonce={refreshNonce}
              autoVerifyingIds={autoVerifyingIds}
              onConfigSaved={loadGlobalData}
              onNotify={showToast}
              onNavigateTab={(tab, extra) => {
                if (extra?.provider) {
                  // Leaving Providers for logs/playground must not write the
                  // one-shot selection intent, or returning via the sidebar
                  // would reopen this provider's drawer.
                  if (tab === 'logs') {
                    setLogsProviderId(extra.provider)
                  }
                  if (tab === 'playground') {
                    setPlaygroundProvider(extra.provider)
                    setPlaygroundModel(extra.model || '')
                    setPlaygroundApiTab(extra.apiTab || '')
                    setPlaygroundAudioSubMode(extra.audioSubMode || '')
                  }
                }
                setCurrentTab(tab as TabType)
              }}
            />
          )}
          {currentTab === 'models' && (
            <ModelsPage
              defaultModel={defaultModel}
              refreshNonce={refreshNonce}
              onSetDefaultModel={handleSetDefaultModel}
              onNavigateToPlayground={(modelId) => {
                setPlaygroundProvider('')
                setPlaygroundModel(modelId)
                setPlaygroundApiTab('')
                setPlaygroundAudioSubMode('')
                setCurrentTab('playground')
              }}
              onNavigateToProvider={(providerId) => {
                setSelectedProviderId(providerId)
                setCurrentTab('providers')
              }}
              onNavigateTab={navigateToTab}
            />
          )}
          {currentTab === 'routes' && (
            <RoutesPage
              onConfigSaved={loadGlobalData}
              refreshNonce={refreshNonce}
              onNotify={showToast}
              onNavigateToProviders={() => setCurrentTab('providers')}
              onNavigateToPlayground={(modelId, apiTab, audioSubMode) => {
                setPlaygroundProvider('')
                setPlaygroundModel(modelId)
                setPlaygroundApiTab(apiTab || '')
                setPlaygroundAudioSubMode(audioSubMode || '')
                setCurrentTab('playground')
              }}
            />
          )}
          {currentTab === 'agents' && (
            <AgentsPage
              onNavigateTab={navigateToTab}
              refreshNonce={refreshNonce}
              onAgentStateChanged={loadGlobalData}
            />
          )}
          {currentTab === 'mcp' && (
            <div className="space-y-4 pb-8">
              <div className="flex flex-col sm:flex-row sm:items-end justify-between gap-3">
                <div>
                  <h2 className="text-2xl font-bold text-label-slate-900 tracking-tight">
                    {t('nav.mcp')}
                  </h2>
                  <p className="text-xs text-label-slate-500 mt-0.5">
                    {t('mcplib.page_subtitle')}
                  </p>
                </div>
              </div>
              <McpLibraryPanel
                onNotify={showToast}
                onOpenPlaygroundMCP={() => navigateToTab('playground', { apiTab: 'mcp' })}
                onOpenProviders={() => navigateToTab('providers', { action: 'add' })}
              />
            </div>
          )}
          {currentTab === 'skills' && (
            <div className="space-y-4 pb-8">
              <div>
                <h2 className="text-2xl font-bold text-label-slate-900 tracking-tight">{t('nav.skills')}</h2>
                <p className="text-xs text-label-slate-500 mt-0.5">{t('skills.page_subtitle')}</p>
              </div>
              <SkillsPanel onNotify={showToast} />
            </div>
          )}
          {currentTab === 'logs' && <LogsPage initialProvider={logsProviderId} />}
          {currentTab === 'playground' && (
            <PlaygroundPage
              initialModel={playgroundModel}
              initialProvider={playgroundProvider}
              initialApiTab={playgroundApiTab || undefined}
              initialAudioSubMode={playgroundAudioSubMode || undefined}
              refreshNonce={refreshNonce}
              onNavigateTab={navigateToTab}
              onConfigChanged={loadGlobalData}
              onInitialModelConsumed={() => {
                setPlaygroundModel('')
                setPlaygroundProvider('')
                setPlaygroundApiTab('')
                setPlaygroundAudioSubMode('')
              }}
            />
          )}
          {currentTab === 'settings' && (
            <SettingsPage
              onConfigSaved={loadGlobalData}
              initialSection={settingsSection}
              onInitialSectionConsumed={() => setSettingsSection('')}
              onNotify={showToast}
            />
          )}
          </Suspense>
        </div>
      </main>
    </div>
  )
}

export default App
