<script lang="ts">
  /**
   * AccessPanel (v2 P1.7) — manage spaces, tokens and page-write policy.
   *
   * Every change takes effect on the next `/mcp` request (no restart). The
   * server requires a recent login for changes; on `reauth_required` the
   * panel shows the inline ReauthForm and retries nothing by itself.
   *
   * A created or rotated token is shown once, in a box the user copies
   * from; it is cleared from state when dismissed. No `{@html}`.
   */
  import { onMount } from 'svelte'
  import {
    accessGet,
    accessActivity,
    accessSpaceAdd,
    accessSpacePolicy,
    accessSpaceOutbound,
    accessSpaceRemove,
    accessTokenCreate,
    accessTokenUpdate,
    accessTokenRotate,
    accessTokenDelete,
    ApiError,
    type AccessView,
    type PageWrite,
    type Outbound,
    type TokenActivity,
  } from '../lib/api'
  import type { ToastStore } from '../lib/toast.svelte'
  import HoloPanel from './HoloPanel.svelte'
  import StateBox from './StateBox.svelte'
  import ReauthForm from './ReauthForm.svelte'

  interface Props {
    toasts: ToastStore
    username?: string | null
  }
  let { toasts, username = null }: Props = $props()

  let view = $state<AccessView | null>(null)
  let loading = $state(false)
  let loadError = $state<string | null>(null)
  let busy = $state(false)
  let needReauth = $state(false)
  let shownToken = $state<{ name: string; token: string; note: string } | null>(null)
  let confirmRemove = $state<string | null>(null)
  // v2 P2.5: calls per token over the last 7 days
  let activity = $state<Record<string, TokenActivity>>({})
  let removedActivity = $state<TokenActivity[]>([])

  // new space form
  let newSpace = $state('')
  let newSpacePolicy = $state<PageWrite>('inbox')

  // new token form
  let tokName = $state('')
  let tokScopes = $state<Record<string, boolean>>({ read: true, propose: true, confirm: false, extract: false, admin: false })
  let tokSpaces = $state<Record<string, boolean>>({})

  function message(cause: unknown, what: string): string {
    if (cause instanceof ApiError) {
      if (cause.code === 'unauthorized') return 'Session expired — sign in again.'
      return `${what}: ${cause.detail ?? cause.code}`
    }
    return `${what}: backend unreachable`
  }

  async function load(): Promise<void> {
    loading = true
    loadError = null
    try {
      view = await accessGet()
      void loadActivity()
    } catch (cause) {
      loadError =
        cause instanceof ApiError && cause.status === 404
          ? 'No token registry configured (set BRAIN_MCP_ACCESS_FILE).'
          : message(cause, 'Load access')
    } finally {
      loading = false
    }
  }

  async function loadActivity(): Promise<void> {
    try {
      const res = await accessActivity(7)
      const map: Record<string, TokenActivity> = {}
      for (const row of res.tokens) map[row.name] = row
      activity = map
      removedActivity = res.tokens.filter((row) => row.removed && row.ok + row.error + row.denied > 0)
    } catch {
      // activity is extra information; the panel works without it
      activity = {}
      removedActivity = []
    }
  }

  function lastUsed(at: string | null | undefined): string {
    if (!at) return 'never'
    const mins = Math.round((Date.now() - new Date(at).getTime()) / 60000)
    if (mins < 1) return 'just now'
    if (mins < 60) return `${mins} min ago`
    if (mins < 48 * 60) return `${Math.round(mins / 60)} h ago`
    return `${Math.round(mins / 1440)} days ago`
  }

  function topTools(row: TokenActivity | undefined): string {
    if (!row || row.tools.length === 0) return ''
    return row.tools.map((t) => `${t.tool} ${t.calls}`).join(', ')
  }

  async function run(what: string, action: () => Promise<AccessView>): Promise<boolean> {
    if (busy) return false
    busy = true
    try {
      const next = await action()
      if (next.created) {
        shownToken = next.created
      }
      view = { ...next, created: undefined }
      toasts.push('success', what)
      return true
    } catch (cause) {
      if (cause instanceof ApiError && cause.code === 'reauth_required') {
        needReauth = true
        toasts.push('warning', 'Sign in again', 'Changing access needs a recent login. Re-enter your password, then try again.')
      } else {
        toasts.push('error', `${what} failed`, message(cause, what))
      }
      return false
    } finally {
      busy = false
    }
  }

  function selected(map: Record<string, boolean>): string[] {
    return Object.entries(map)
      .filter(([, on]) => on)
      .map(([k]) => k)
  }

  async function addSpace(event: SubmitEvent): Promise<void> {
    event.preventDefault()
    const name = newSpace.trim()
    if (!name) return
    if (await run(`Space ${name} added`, () => accessSpaceAdd(name, newSpacePolicy))) {
      newSpace = ''
    }
  }

  async function createToken(event: SubmitEvent): Promise<void> {
    event.preventDefault()
    const name = tokName.trim()
    const scopes = selected(tokScopes)
    const spaces = tokScopes.admin ? ['*'] : selected(tokSpaces)
    if (!name || scopes.length === 0 || spaces.length === 0) {
      toasts.push('warning', 'Token not created', 'Give it a name, at least one scope and one space.')
      return
    }
    if (await run(`Token ${name} created`, () => accessTokenCreate({ name, scopes, spaces }))) {
      tokName = ''
    }
  }

  function toggleTokenSpace(name: string, spaces: string[], space: string): void {
    const next = spaces.includes(space) ? spaces.filter((s) => s !== space) : [...spaces, space]
    void run(`Token ${name} updated`, () => accessTokenUpdate(name, { spaces: next }))
  }

  async function copyToken(): Promise<void> {
    if (!shownToken) return
    try {
      await navigator.clipboard.writeText(shownToken.token)
      toasts.push('success', 'Copied')
    } catch {
      toasts.push('warning', 'Copy failed', 'Select the token and copy it by hand.')
    }
  }

  onMount(() => {
    void load()
  })
</script>

<HoloPanel label="Access" title="Spaces & tokens" ariaLabel="Spaces, tokens and policy" ariaBusy={loading || busy}>
  {#if needReauth}
    <div class="acc-reauth">
      <ReauthForm usernamePrefill={username} onsuccess={() => { needReauth = false; toasts.push('success', 'Signed in again', 'Try the change again.') }} />
    </div>
  {/if}

  {#if shownToken}
    <div class="acc-token" role="alert">
      <p><strong>New token for {shownToken.name}</strong> — {shownToken.note}</p>
      <code class="acc-secret">{shownToken.token}</code>
      <div class="acc-row">
        <button type="button" class="action action-secondary" onclick={() => void copyToken()}>Copy</button>
        <button type="button" class="action action-cancel" onclick={() => (shownToken = null)}>I saved it</button>
      </div>
    </div>
  {/if}

  <StateBox loading={loading} error={loadError} empty={view === null && !loading} emptyText="No access data.">
    {#if view}
      <p class="acc-note">
        Changes apply to the next agent request; no restart. File: <span class="acc-mono">{view.file ?? 'in memory'}</span>
      </p>

      <h3 class="acc-title">Spaces</h3>
      <table class="acc-table">
        <thead><tr><th>Space</th><th>Page writes</th><th>Send to AI</th><th>Tokens</th><th></th></tr></thead>
        <tbody>
          {#each view.spaces as space (space.name)}
            <tr>
              <td class="acc-mono">{space.name}{space.default ? ' (default)' : ''}</td>
              <td>
                <select
                  value={space.page_write}
                  disabled={busy}
                  onchange={(e) =>
                    void run(`Policy for ${space.name} changed`, () =>
                      accessSpacePolicy(space.name, (e.currentTarget as HTMLSelectElement).value as PageWrite))}
                >
                  <option value="auto">auto (write at once)</option>
                  <option value="inbox">inbox (needs approval)</option>
                </select>
              </td>
              <td>
                <select
                  value={space.outbound}
                  disabled={busy}
                  onchange={(e) =>
                    void run(`AI rule for ${space.name} changed`, () =>
                      accessSpaceOutbound(space.name, (e.currentTarget as HTMLSelectElement).value as Outbound))}
                >
                  <option value="deny">deny (stays on this server)</option>
                  <option value="allow">allow (after secret filter)</option>
                </select>
              </td>
              <td class="acc-mono">{space.tokens.join(', ') || '—'}</td>
              <td>
                {#if !space.default}
                  {#if confirmRemove === space.name}
                    <span class="acc-confirm">
                      Remove from search and tokens? Files stay in Git.
                      <button type="button" class="action action-danger" disabled={busy}
                        onclick={() => { confirmRemove = null; void run(`Space ${space.name} removed`, () => accessSpaceRemove(space.name)) }}>Remove</button>
                      <button type="button" class="action action-cancel" onclick={() => (confirmRemove = null)}>Cancel</button>
                    </span>
                  {:else}
                    <button type="button" class="action action-danger" disabled={busy} onclick={() => (confirmRemove = space.name)}>Remove</button>
                  {/if}
                {/if}
              </td>
            </tr>
          {/each}
        </tbody>
      </table>
      <form class="acc-row" onsubmit={(e) => void addSpace(e)}>
        <input type="text" placeholder="new space name (a-z, 0-9, -, _)" bind:value={newSpace} aria-label="New space name" />
        <select bind:value={newSpacePolicy} aria-label="Page writes for the new space">
          <option value="inbox">inbox</option>
          <option value="auto">auto</option>
        </select>
        <button type="submit" class="action action-secondary" disabled={busy || !newSpace.trim()}>Add space</button>
      </form>

      <h3 class="acc-title">Tokens</h3>
      <table class="acc-table">
        <thead><tr><th>Name</th><th>Scopes</th><th>Spaces</th><th>State</th><th>Last 7 days</th><th></th></tr></thead>
        <tbody>
          {#each view.tokens as tok (tok.name)}
            <tr class:acc-off={tok.disabled}>
              <td class="acc-mono">{tok.name}</td>
              <td class="acc-mono">{tok.scopes.join(', ')}</td>
              <td>
                {#if tok.spaces.includes('*')}
                  <span class="acc-mono">* (all)</span>
                {:else}
                  {#each view.spaces as space (space.name)}
                    <label class="acc-check">
                      <input type="checkbox" checked={tok.spaces.includes(space.name)} disabled={busy}
                        onchange={() => toggleTokenSpace(tok.name, tok.spaces, space.name)} />
                      {space.name}
                    </label>
                  {/each}
                {/if}
              </td>
              <td>{tok.disabled ? 'disabled' : 'active'}</td>
              <td title={topTools(activity[tok.name])}>
                {#if activity[tok.name]}
                  {activity[tok.name].ok} ok
                  {#if activity[tok.name].error > 0}· {activity[tok.name].error} errors{/if}
                  {#if activity[tok.name].denied > 0}· <strong>{activity[tok.name].denied} refused</strong>{/if}
                  <br /><span class="acc-mono">last used {lastUsed(activity[tok.name].last_at)}</span>
                {:else}
                  —
                {/if}
              </td>
              <td class="acc-actions">
                <button type="button" class="action action-secondary" disabled={busy}
                  onclick={() => void run(`Token ${tok.name} ${tok.disabled ? 'enabled' : 'disabled'}`, () => accessTokenUpdate(tok.name, { disabled: !tok.disabled }))}>
                  {tok.disabled ? 'Enable' : 'Disable'}
                </button>
                {#if tok.has_bearer}
                  <button type="button" class="action action-secondary" disabled={busy}
                    onclick={() => void run(`Token ${tok.name} rotated`, () => accessTokenRotate(tok.name))}>Rotate</button>
                {/if}
                <button type="button" class="action action-danger" disabled={busy}
                  onclick={() => void run(`Token ${tok.name} deleted`, () => accessTokenDelete(tok.name))}>Delete</button>
              </td>
            </tr>
          {/each}
        </tbody>
      </table>

      {#if removedActivity.length > 0}
        <p class="acc-mono">
          Deleted tokens with calls in the last 7 days:
          {removedActivity.map((r) => `${r.name} (${r.ok + r.error + r.denied}, last ${lastUsed(r.last_at)})`).join(', ')}
        </p>
      {/if}

      <form class="acc-new" onsubmit={(e) => void createToken(e)}>
        <input type="text" placeholder="token name, e.g. n8n" bind:value={tokName} aria-label="New token name" />
        <fieldset>
          <legend>Scopes</legend>
          {#each view.scopes as scope (scope)}
            <label class="acc-check"><input type="checkbox" bind:checked={tokScopes[scope]} /> {scope}</label>
          {/each}
        </fieldset>
        {#if !tokScopes.admin}
          <fieldset>
            <legend>Spaces</legend>
            {#each view.spaces as space (space.name)}
              <label class="acc-check"><input type="checkbox" bind:checked={tokSpaces[space.name]} /> {space.name}</label>
            {/each}
          </fieldset>
        {/if}
        <button type="submit" class="action action-secondary" disabled={busy}>Create token</button>
      </form>
    {/if}
  </StateBox>
</HoloPanel>

<style>
  .acc-note { margin: 0 0 var(--space-sm); color: var(--color-text-muted, inherit); font-size: var(--text-small, 0.85rem); }
  .acc-title {
    margin: var(--space-md, 1rem) 0 var(--space-xs, 0.4rem);
    font-family: var(--font-display); font-size: var(--text-label);
    color: var(--holo-cyan); letter-spacing: 0.04em; text-transform: uppercase;
  }
  .acc-table { width: 100%; border-collapse: collapse; }
  .acc-table th, .acc-table td { text-align: left; padding: 0.3rem 0.5rem; border-bottom: 1px solid var(--color-hairline); vertical-align: top; }
  .acc-mono { font-family: var(--font-mono, monospace); }
  .acc-row, .acc-new { display: flex; flex-wrap: wrap; gap: 0.5rem; align-items: center; margin-top: 0.5rem; }
  .acc-new fieldset { border: 1px solid var(--color-hairline); padding: 0.2rem 0.5rem; }
  .acc-check { display: inline-flex; gap: 0.25rem; margin-right: 0.6rem; align-items: center; }
  .acc-actions { display: flex; gap: 0.3rem; flex-wrap: wrap; }
  .acc-off { opacity: 0.55; }
  .acc-token { border: 1px solid var(--holo-cyan); padding: 0.6rem; margin-bottom: 0.8rem; }
  .acc-secret { display: block; word-break: break-all; user-select: all; padding: 0.4rem; background: var(--color-surface-2, rgba(0,0,0,0.3)); }
  .acc-confirm { display: inline-flex; gap: 0.3rem; align-items: center; flex-wrap: wrap; }
  .acc-reauth { margin-bottom: 0.8rem; }
  .action {
    min-height: 32px; padding: var(--space-xs) var(--space-sm);
    border-radius: var(--radius-md); border: 1px solid var(--color-hairline);
    background: transparent; color: var(--text-primary);
    font-family: var(--font-body); font-size: var(--text-body);
    cursor: pointer;
  }
  .action:disabled { opacity: 0.5; cursor: default; }
  .action-secondary { border-color: var(--color-accent); color: var(--color-accent); }
  .action-secondary:hover:not(:disabled) { background: var(--surface-accent-soft); }
  .action-danger { border-color: var(--color-danger); color: var(--color-danger); }
  .action-danger:hover:not(:disabled) { background: var(--surface-danger-soft); }
  .action-cancel { color: var(--text-secondary); }
</style>
