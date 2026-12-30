import assert from 'node:assert/strict'
import { test } from 'node:test'

const tokenKey = 'ylcc-dashboard-token'
const sessionKey = 'ylcc-dashboard-session'
const endpoint = '/v1/dashboard-session'

function storage() {
  const data = new Map<string, string>()
  return {
    data,
    getItem: (key: string) => data.get(key) ?? null,
    setItem: (key: string, value: string) => data.set(key, value),
    removeItem: (key: string) => data.delete(key),
  }
}

let instance = 0
function openTab(): Promise<typeof import('../src/lib/session.ts')> {
  return import('../src/lib/session.ts?tab=' + ++instance)
}

function browser() {
  const local = storage()
  const tab = storage()
  const calls: { path: string; method: string; bearer: string | null; id: string | null }[] = []
  let grants = 0
  let renewStatus = 200
  const apiStatuses: number[] = []
  const request = async (path: string, init: RequestInit) => {
    const headers = new Headers(init.headers)
    const method = init.method ?? 'GET'
    const id = headers.get('X-YLCC-Session')
    calls.push({ path, method, bearer: headers.get('Authorization'), id })
    if (path !== endpoint) return new Response(null, { status: apiStatuses.shift() ?? 200 })
    if (method === 'DELETE') return new Response(null, { status: 204 })
    if (method === 'PUT' && renewStatus !== 200) return new Response(null, { status: renewStatus })
    return Response.json({ id: 'sid', access_token: 'access' + ++grants, expires_in: 900 })
  }
  Object.defineProperties(globalThis, {
    localStorage: { value: local, configurable: true },
    sessionStorage: { value: tab, configurable: true },
    fetch: { value: request, configurable: true, writable: true },
  })
  return { local, tab, calls, apiStatuses, setRenewal: (status: number) => { renewStatus = status } }
}

test('password login stores only the session ID and restores a browser with a single renewal', async () => {
  const { local, tab, calls } = browser()
  const first = await openTab()
  await first.signIn('test password', true)
  assert.deepEqual([...local.data], [[sessionKey, 'sid']])
  assert.equal(tab.data.size, 0)
  assert.deepEqual(calls[0], {
    path: endpoint, method: 'POST', bearer: 'Bearer ' + await first.hashPassword('test password'), id: null,
  })
  const reopened = await openTab()
  assert.equal(reopened.signedIn(), true)
  await Promise.all(['/one', '/two', '/three'].map(path => reopened.authorizedFetch(path)))
  assert.deepEqual(calls[1], { path: endpoint, method: 'PUT', id: 'sid', bearer: null })
  assert.deepEqual(calls.slice(2).map(c => c.bearer), Array(3).fill('Bearer access2'))
  reopened.signOut()
  assert.deepEqual(calls.at(-1), { path: endpoint, method: 'DELETE', id: 'sid', bearer: null })
  assert.equal(local.data.size, 0)
  assert.equal((await openTab()).signedIn(), false)
})

test('concurrent unauthorized requests share a refresh and retry only once; 403 is final', async () => {
  const { local, calls, apiStatuses } = browser()
  local.setItem(sessionKey, 'sid')
  const session = await openTab()
  apiStatuses.push(401, 401, 200, 401, 403)
  const outcomes = await Promise.all(['/one', '/two'].map(path => session.authorizedFetch(path)))
  assert.deepEqual(outcomes.map(response => response.status), [200, 401])
  assert.equal((await session.authorizedFetch('/admin')).status, 403)
  assert.equal(calls.filter(call => call.method === 'PUT').length, 2)
  assert.deepEqual(calls.filter(call => call.path !== endpoint).map(c => c.bearer),
    ['Bearer access1', 'Bearer access1', 'Bearer access2', 'Bearer access2', 'Bearer access2'])
})

test('a temporary outage allows retry, while expired refresh returns an authentication error', async () => {
  const { local, setRenewal } = browser()
  local.setItem(sessionKey, 'sid')
  const session = await openTab()
  setRenewal(503)
  await assert.rejects(session.authorizedFetch('/one'), /503/)
  assert.equal(session.signedIn(), true)
  setRenewal(401)
  await assert.rejects(session.authorizedFetch('/one'), session.AuthError)
  assert.equal(session.signedIn(), false)
})

test('a delayed 401 cannot trigger a second renewal after the session is rejected', async () => {
  const { local, calls, setRenewal, apiStatuses } = browser()
  local.setItem(sessionKey, 'sid')
  const session = await openTab()
  await session.authorizedFetch('/first')
  const request = globalThis.fetch
  const late = Promise.withResolvers<Response>()
  const started = Promise.withResolvers<void>()
  globalThis.fetch = (url, init) => {
    if (url !== '/late') return request(url, init)
    started.resolve()
    return late.promise
  }
  const pending = session.authorizedFetch('/late')
  await started.promise
  setRenewal(401)
  apiStatuses.push(401)
  await assert.rejects(session.authorizedFetch('/early'), session.AuthError)
  late.resolve(new Response(null, { status: 401 }))
  await assert.rejects(pending, /sign-in changed/)
  assert.deepEqual(calls.map(call => call.method), ['PUT', 'GET', 'GET', 'PUT', 'DELETE'])
  assert.equal(local.data.size, 0)
})

test('continued use renews before the short access token expires', async (t) => {
  const { local, calls } = browser()
  let now = 100000
  t.mock.method(Date, 'now', () => now)
  local.setItem(sessionKey, 'sid')
  const session = await openTab()
  await session.authorizedFetch('/first')
  now += 10 * 60 * 1000
  await session.authorizedFetch('/during')
  now += 5 * 60 * 1000 - 1000
  await session.authorizedFetch('/later')
  assert.deepEqual(calls.map(call => call.bearer), [null, 'Bearer access1', 'Bearer access1', null, 'Bearer access2'])
})

test('disconnect during a renewal prevents replay and cannot restore the login', async () => {
  const { local, calls } = browser()
  local.setItem(sessionKey, 'sid')
  const session = await openTab()
  const request = session.authorizedFetch('/action', { method: 'POST' })
  session.signOut()
  await assert.rejects(request, /sign-in changed/)
  assert.deepEqual(calls.map(call => call.method), ['PUT', 'DELETE'])
  assert.equal(local.data.size, 0)
})

test('legacy tab credentials migrate once; a CLI token replaces that session and never refreshes', async () => {
  const { local, tab, calls, apiStatuses } = browser()
  tab.setItem(tokenKey, 'previous-digest')
  const session = await openTab()
  await session.authorizedFetch('/one')
  assert.equal(calls[0].bearer, 'Bearer previous-digest')
  assert.equal(tab.data.size, 0)
  let url = ''
  Object.defineProperty(globalThis, 'window', { configurable: true, value: {
    location: { hash: '#token=pool', pathname: '/', search: '?worker=test' },
    history: { replaceState: (_state: unknown, _name: string, value: string) => { url = value } },
  } })
  session.consumeHashToken()
  assert.equal(url, '/?worker=test')
  assert.deepEqual([...local.data], [[tokenKey, 'pool']])
  apiStatuses.push(401)
  assert.equal((await session.authorizedFetch('/two')).status, 401)
  assert.deepEqual(calls.map(call => call.method), ['POST', 'GET', 'DELETE', 'GET'])
  assert.equal(calls.at(-1)?.bearer, 'Bearer pool')
})

test('Hub token sign-in checks whoami and persists the original token', async () => {
  const { local, calls } = browser()
  const session = await openTab()
  await session.signIn('requester', false)
  assert.equal(calls[0].path, '/v1/whoami')
  assert.equal(local.getItem(tokenKey), 'requester')
  await (await openTab()).authorizedFetch('/one')
  assert.deepEqual(calls.map(call => call.bearer), ['Bearer requester', 'Bearer requester'])
})

test('an older tab writing a direct token cannot leave an admin session behind after logout', async () => {
  const { local, tab, calls } = browser()
  local.setItem(sessionKey, 'sid')
  local.setItem(tokenKey, 'requester')
  tab.setItem(tokenKey, 'previous-digest')
  const session = await openTab()
  await session.authorizedFetch('/one')
  assert.deepEqual(calls[0], { path: endpoint, method: 'DELETE', id: 'sid', bearer: null })
  assert.equal(calls[1].bearer, 'Bearer requester')
  session.signOut()
  assert.equal((await openTab()).signedIn(), false)
  assert.equal(local.data.size + tab.data.size, 0)
})
