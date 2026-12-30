const tokenKey = 'ylcc-dashboard-token'
const sessionKey = 'ylcc-dashboard-session'
const endpoint = '/v1/dashboard-session'

export class AuthError extends Error {
  constructor() {
    super('Sign in again with the Hub token or dashboard password.')
  }
}

type PasswordSession = {
  id?: string
  digest?: string
  access?: string
  renewAt?: number
  pending?: Promise<string>
}
type Login = { token: string } | PasswordSession

function restore(): Login | undefined {
  const token = localStorage.getItem(tokenKey)
  const id = localStorage.getItem(sessionKey)
  if (token || id) sessionStorage.removeItem(tokenKey)
  if (token) {
    // A tab still running the previous dashboard can write a token without clearing the session.
    if (id) {
      localStorage.removeItem(sessionKey)
      revoke(id)
    }
    return { token }
  }
  if (id) return { id }
  // Exchange an open tab's pre-upgrade password digest once.
  const digest = sessionStorage.getItem(tokenKey)
  if (digest) return { digest }
}

let current = restore()

export function signedIn() {
  return current !== undefined
}

export function watchSignIn() {
  window.addEventListener('storage', (event) => {
    if (event.storageArea === localStorage && (!event.key || event.key === tokenKey || event.key === sessionKey)) {
      sessionStorage.removeItem(tokenKey)
      window.location.reload()
    }
  })
}

function revoke(id: string) {
  // Always forget the local sign-in, even when the Hub is unreachable.
  void fetch(endpoint, {
    method: 'DELETE', headers: { 'X-YLCC-Session': id }, keepalive: true,
  }).catch(() => {})
}

export function signOut() {
  const login = current
  current = undefined
  sessionStorage.removeItem(tokenKey)
  if (!login) return
  if ('token' in login) {
    if (localStorage.getItem(tokenKey) === login.token) localStorage.removeItem(tokenKey)
  } else if (login.id) {
    if (localStorage.getItem(sessionKey) === login.id) localStorage.removeItem(sessionKey)
    revoke(login.id)
  }
}

function saveToken(token: string) {
  signOut()
  localStorage.setItem(tokenKey, token)
  current = { token }
}

/** Accept a CLI handoff before rendering. Never renew a Hub token as a password session. */
export function consumeHashToken() {
  const token = new URLSearchParams(window.location.hash.slice(1)).get('token')
  if (!token) return
  saveToken(token)
  window.history.replaceState(null, '', window.location.pathname + window.location.search)
}

export async function hashPassword(value: string): Promise<string> {
  if (!globalThis.crypto?.subtle) throw new Error('Password login requires HTTPS or localhost.')
  const digest = await crypto.subtle.digest('SHA-256', new TextEncoder().encode(value))
  return Array.from(new Uint8Array(digest))
    .map((byte) => byte.toString(16).padStart(2, '0'))
    .join('')
}

function checkCurrent(login: Login) {
  if (login !== current) throw new Error('The dashboard sign-in changed.')
}

async function exchange(session: PasswordSession) {
  const response = await fetch(endpoint, session.id
    ? { method: 'PUT', headers: { 'X-YLCC-Session': session.id } }
    : { method: 'POST', headers: { Authorization: `Bearer ${session.digest}` } })
  checkCurrent(session)
  if (response.status === 401) {
    // Stop late responses from the same poll from starting another rejected renewal.
    signOut()
    throw new AuthError()
  }
  if (!response.ok) throw new Error(`Could not renew the dashboard session (HTTP ${response.status}).`)
  const grant: { id: string; access_token: string; expires_in: number } = await response.json()
  checkCurrent(session)
  if (!session.id) {
    session.id = grant.id
    localStorage.setItem(sessionKey, grant.id)
    sessionStorage.removeItem(tokenKey)
    delete session.digest
  }
  session.access = grant.access_token
  session.renewAt = Date.now() + (grant.expires_in - 15) * 1000
  return grant.access_token
}

function accessToken(login: Login) {
  if ('token' in login) return login.token
  if (login.access && login.renewAt && Date.now() < login.renewAt) return login.access
  // A dashboard poll fans out to multiple endpoints. Share one renewal per tab.
  login.pending ??= exchange(login).finally(() => { delete login.pending })
  return login.pending
}

function send(path: string, token: string, init?: RequestInit) {
  const headers = new Headers(init?.headers)
  headers.set('Authorization', `Bearer ${token}`)
  return fetch(path, { ...init, headers, cache: 'no-store' })
}

export async function signIn(value: string, password: boolean) {
  if (!password) {
    const response = await send('/v1/whoami', value)
    if (response.status === 401) throw new AuthError()
    if (!response.ok) throw new Error(`Hub returned ${response.status}`)
    saveToken(value)
    return
  }
  const session: PasswordSession = { digest: await hashPassword(value) }
  current = session
  try {
    await accessToken(session)
  } catch (error) {
    if (current === session) signOut()
    throw error
  }
}

export async function authorizedFetch(path: string, init?: RequestInit) {
  const login = current
  if (!login) throw new AuthError()
  const token = await accessToken(login)
  checkCurrent(login)
  const response = await send(path, token, init)
  checkCurrent(login)
  if (response.status !== 401 || 'token' in login) return response
  // The Hub may have restarted. Another request may already have renewed this token.
  if (login.access === token) delete login.access
  const renewed = await accessToken(login)
  checkCurrent(login)
  const retry = await send(path, renewed, init)
  checkCurrent(login)
  return retry
}
