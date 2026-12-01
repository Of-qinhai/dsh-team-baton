import assert from 'node:assert/strict'
import { spawn, execFile } from 'node:child_process'
import { randomBytes, randomUUID, createHash } from 'node:crypto'
import { mkdtemp, mkdir, writeFile, readFile, rm, realpath } from 'node:fs/promises'
import { createServer } from 'node:http'
import { createServer as createSocketServer } from 'node:net'
import { tmpdir } from 'node:os'
import { join, resolve } from 'node:path'
import { setTimeout as delay } from 'node:timers/promises'
import { promisify } from 'node:util'
import { DispatchWorker, JobStore } from '../dsh-baton/jobs.js'

const batonBinary = resolve(process.argv[2] ?? 'baton-server/target/debug/baton-server')
const feishuBinary = resolve(process.argv[3] ?? '../feishu-bro/target/debug/feishu-bro')
const temporary = await mkdtemp(join(tmpdir(), 'baton-dispatch-smoke-'))
const children = []
const replies = []
let socket
let runner
let batonBase
const acknowledgedMessages = new Set()
const workerId = randomUUID()
const bridgeToken = randomBytes(32).toString('hex')
const workerToken = randomBytes(32).toString('hex')
const dispatchWorkerToken = randomBytes(32).toString('hex')
const encryptionKey = randomBytes(16).toString('hex')
const verificationToken = randomBytes(16).toString('hex')
const execute = promisify(execFile)
async function git(cwd, ...args) { return (await execute('git', args, { cwd })).stdout.trim() }

async function freePort() {
  const probe = createSocketServer()
  await new Promise(resolveListen => probe.listen(0, '127.0.0.1', resolveListen))
  const port = probe.address().port
  await new Promise(resolveClose => probe.close(resolveClose))
  return port
}

async function until(check, message) {
  const deadline = Date.now() + 20000
  while (Date.now() < deadline) {
    const value = await check()
    if (value) return value
    await delay(50)
  }
  throw new Error(message)
}

function start(binary, env) {
  const child = spawn(binary, [], { env: { ...process.env, ...env }, stdio: ['ignore', 'ignore', 'pipe'] })
  child.stderr.on('data', () => {})
  children.push(child)
  return child
}

const fakeFeishu = createServer(async (request, response) => {
  const chunks = []
  for await (const chunk of request) chunks.push(chunk)
  const body = chunks.length ? JSON.parse(Buffer.concat(chunks).toString('utf8')) : {}
  if (request.url === '/api/dispatch') {
    const upstream = await fetch(batonBase + '/api/dispatch', { method: 'POST', headers: { 'content-type': 'application/json', authorization: request.headers.authorization ?? '' }, body: JSON.stringify(body) })
    const result = await upstream.text()
    if (upstream.ok && body.action === 'ack' && body.data.messageId) acknowledgedMessages.add(body.data.messageId)
    response.writeHead(upstream.status, { 'content-type': 'application/json' })
    response.end(result)
    return
  }
  let result
  if (request.url === '/open-apis/auth/v3/tenant_access_token/internal') result = { code: 0, tenant_access_token: randomBytes(16).toString('hex'), expire: 7200 }
  else if (request.url === '/open-apis/bot/v3/info') result = { code: 0, bot: { open_id: 'ou_smoke_bot' } }
  else if (/^\/open-apis\/im\/v1\/messages\/[^/]+\/reply$/.test(request.url)) {
    const messageId = `om_response_${replies.length + 1}`
    replies.push({ ...body, messageId })
    result = { code: 0, data: { message_id: messageId } }
  } else if (request.url.startsWith('/open-apis/im/v1/messages')) result = { code: 0, data: { items: [] } }
  else result = { choices: [{ message: { content: 'SYNTHETIC_CHAT_RESPONSE' } }] }
  response.writeHead(200, { 'content-type': 'application/json' })
  response.end(JSON.stringify(result))
})

try {
  await new Promise(resolveListen => fakeFeishu.listen(0, '127.0.0.1', resolveListen))
  const fakePort = fakeFeishu.address().port
  const batonPort = await freePort()
  const gatewayPort = await freePort()
  const settings = join(temporary, 'dispatch.json')
  await writeFile(settings, JSON.stringify({ workerTokens: { [workerId]: dispatchWorkerToken }, projects: [{ key: 'demo', urlPrefixes: ['https://project.feishu.cn/demo/'], chatIds: ['oc_smoke'], senderIds: ['ou_smoke_user'], workerIds: [workerId] }] }), { mode: 0o600 })
  start(batonBinary, {
    BATON_SECRET: workerToken, BATON_DB: join(temporary, 'baton.db'), BATON_BIND: `127.0.0.1:${batonPort}`,
    TRUSTED_PROXY_CIDRS: '', BATON_BRIDGE_TOKEN: bridgeToken, BATON_DISPATCH_CONFIG: settings,
  })
  batonBase = `http://127.0.0.1:${batonPort}`
  await until(async () => { try { return (await fetch(batonBase + '/healthz')).ok } catch { return false } }, 'Baton did not start')
  start(feishuBinary, {
    LISTEN_ADDR: `127.0.0.1:${gatewayPort}`, FEISHU_VERIFICATION_TOKEN: verificationToken, FEISHU_ENCRYPT_KEY: encryptionKey,
    FEISHU_APP_ID: 'cli_smoke', FEISHU_APP_SECRET: randomBytes(16).toString('hex'), FEISHU_BASE_URL: `http://127.0.0.1:${fakePort}/open-apis`,
    LLM_BASE_URL: `http://127.0.0.1:${fakePort}/v1`, LLM_API_KEY: randomBytes(16).toString('hex'), LLM_MODEL: 'synthetic-model',
    BATON_BASE_URL: `http://127.0.0.1:${fakePort}`, BATON_BRIDGE_TOKEN: bridgeToken,
  })
  await until(async () => { try { return (await fetch(`http://127.0.0.1:${gatewayPort}/readyz`)).ok } catch { return false } }, 'Feishu gateway did not start')
  const pending = new Map()
  socket = new WebSocket(`ws://127.0.0.1:${batonPort}/ws`)
  socket.addEventListener('message', ({ data }) => {
    const message = JSON.parse(data)
    const request = pending.get(message.id)
    if (!request) return
    pending.delete(message.id)
    clearTimeout(request.timer)
    if (message.type === 'ok') request.resolve(message.data)
    else request.reject(new Error(`Worker request failed: ${message.code}`))
  })
  await new Promise((resolveOpen, rejectOpen) => { socket.addEventListener('open', resolveOpen, { once: true }); socket.addEventListener('error', () => rejectOpen(new Error('Worker connection failed')), { once: true }) })
  function worker(type, data = {}) {
    return new Promise((resolveRequest, rejectRequest) => {
      const id = randomUUID()
      const timer = setTimeout(() => { pending.delete(id); rejectRequest(new Error('Worker request timed out')) }, 5000)
      pending.set(id, { resolve: resolveRequest, reject: rejectRequest, timer })
      socket.send(JSON.stringify({ id, type, data: type.startsWith('job.') ? { workerToken: dispatchWorkerToken, ...data } : data }))
    })
  }
  await worker('hello', { protocolVersion: 1, secret: workerToken, userId: workerId, displayName: 'Synthetic worker' })
  await assert.rejects(worker('job.claim', { projects: ['demo'], workerToken: 'incorrect-worker-proof' }))
  const root = await realpath(temporary)
  const repository = join(root, 'source')
  await mkdir(repository)
  await git(repository, 'init', '-b', 'fixture-base')
  await git(repository, 'config', 'user.name', 'Synthetic Fixture')
  await git(repository, 'config', 'user.email', 'fixture@example.test')
  await writeFile(join(repository, 'example.txt'), 'baseline')
  await git(repository, 'add', 'example.txt')
  await git(repository, 'commit', '-m', 'fixture baseline')
  await git(repository, 'clone', '--bare', repository, join(root, 'remote.git'))
  await git(repository, 'remote', 'add', 'origin', join(root, 'remote.git'))
  await writeFile(join(repository, 'example.txt'), 'uncommitted user work')
  const store = new JobStore(join(root, 'jobs.json'))
  await store.load()
  let currentPrompt
  let createdSessions = 0
  let promptCount = 0
  runner = new DispatchWorker({
    connection: { authenticated: true, request: worker }, store,
    configuration: { version: 1, workerToken: dispatchWorkerToken, workspaceRoot: join(root, 'worktrees'), projects: [{ key: 'demo', repositories: [{ key: 'app', path: repository, remote: 'origin', baseRef: 'refs/remotes/origin/fixture-base', targetRef: 'refs/heads/fixture-base', writable: true }], materials: { reader: 'meegle', linkedTools: [] } }] },
    materials: async () => ({ text: 'Synthetic work-item details', linkedSources: [], linkedTools: [] }),
    adapter: {
      async create() { createdSessions++; return { sessionId: 'session-synthetic' } },
      async state() { return { cursor: promptCount * 10, running: false, queue: [], pendingInput: [] } },
      async prompt({ text }) { currentPrompt = text; promptCount++; return { accepted: true } },
      async wait() {
        const token = /"token":"([^"]+)","round":([0-9]+)/.exec(currentPrompt)
        assert.ok(token)
        const result = { token: token[1], round: Number(token[2]), status: 'delivered', summary: promptCount === 1 ? 'SMOKE_RESULT_ONE' : 'SMOKE_RESULT_TWO', sources: [] }
        return { reason: 'idle', state: { cursor: promptCount * 10 + 1, running: false, queue: [], pendingInput: [] }, output: { records: [{ type: 'event', event: { type: 'assistant/message', data: { message: { content: [{ type: 'text', text: 'BATON_RESULT ' + JSON.stringify(result) }] } } } }] } }
      },
    },
  })
  async function sendMessage(messageId, text, parentId) {
    const timestamp = String(Math.floor(Date.now() / 1000))
    const payload = {
      schema: '2.0', header: { event_id: `event_${messageId}`, event_type: 'im.message.receive_v1', app_id: 'cli_smoke', token: verificationToken },
      event: { sender: { sender_type: 'user', sender_id: { open_id: 'ou_smoke_user' } }, message: {
        message_id: messageId, chat_id: 'oc_smoke', chat_type: 'group', message_type: 'text', create_time: String(Date.now()),
        content: JSON.stringify({ text: '@_user_1 ' + text }), mentions: [{ key: '@_user_1', id: { open_id: 'ou_smoke_bot' } }],
        ...(parentId ? { parent_id: parentId } : {}),
      } },
    }
    const body = JSON.stringify(payload)
    const signature = createHash('sha256').update(timestamp + 'smoke-nonce' + encryptionKey).update(body).digest('hex')
    const response = await fetch(`http://127.0.0.1:${gatewayPort}/feishu/events`, { method: 'POST', headers: {
      'content-type': 'application/json', 'X-Lark-Request-Timestamp': timestamp, 'X-Lark-Request-Nonce': 'smoke-nonce', 'X-Lark-Signature': signature,
    }, body })
    assert.equal(response.status, 200)
  }
  await sendMessage('om_task_1', 'https://project.feishu.cn/demo/issue/detail/123')
  const claimed = await until(async () => { await runner.tick(); return Object.values(store.data.jobs)[0] }, 'Task was not submitted')
  const jobId = claimed.id
  assert.equal(claimed.round, 1)
  await runner.tick()
  assert.equal(store.data.jobs[jobId].status, 'delivered')
  const firstManifest = structuredClone(store.data.jobs[jobId].manifest)
  assert.equal(await readFile(join(firstManifest.repositories[0].path, 'example.txt'), 'utf8'), 'baseline')
  const delivered = await until(() => replies.find(reply => JSON.stringify(reply.content).includes('SMOKE_RESULT_ONE')), 'First result was not notified')
  await until(() => acknowledgedMessages.has(delivered.messageId), 'Notification reply association was not persisted')
  await sendMessage('om_task_1', 'https://project.feishu.cn/demo/issue/detail/123')
  await sendMessage('om_followup_1', `任务 ${jobId} 请补充边界检查`, delivered.messageId)
  const followup = await until(async () => { await runner.tick(); const value = store.data.jobs[jobId]; return value?.round === 2 ? value : null }, 'Follow-up did not reach original job')
  assert.equal(followup.id, jobId)
  await runner.tick()
  assert.equal(store.data.jobs[jobId].status, 'delivered')
  assert.deepEqual(store.data.jobs[jobId].manifest, firstManifest)
  assert.equal(createdSessions, 1)
  assert.equal(promptCount, 2)
  assert.equal(await readFile(join(repository, 'example.txt'), 'utf8'), 'uncommitted user work')
  await until(() => replies.find(reply => JSON.stringify(reply.content).includes('SMOKE_RESULT_TWO')), 'Second result was not notified')
  const jobs = await worker('job.list')
  assert.equal(jobs.jobs.length, 1)
  assert.equal(jobs.jobs[0].round, 2)
  assert.equal(replies.filter(reply => JSON.stringify(reply.content).includes('SMOKE_RESULT_ONE')).length, 1)
  assert.equal(replies.filter(reply => JSON.stringify(reply.content).includes('SMOKE_RESULT_TWO')).length, 1)
  console.log(JSON.stringify({ ok: true, signedFeishuIntake: true, durableQueue: true, actualPluginWorker: true, isolatedGitWorktree: true, dirtyCheckoutPreserved: true, fixedBaseline: true, notification: true, followupSameSession: true, rounds: 2, duplicateSuppressed: true, realFeishuMessages: false, realModelCalls: false, dshAdapter: 'synthetic', materialsReader: 'synthetic' }))
} finally {
  runner?.stop()
  socket?.close()
  for (const child of children) child.kill('SIGTERM')
  await Promise.all(children.map(child => new Promise(resolveExit => { if (child.exitCode !== null) return resolveExit(); const timer = setTimeout(() => { child.kill('SIGKILL'); resolveExit() }, 2500); child.once('exit', () => { clearTimeout(timer); resolveExit() }) })))
  await new Promise(resolveClose => fakeFeishu.close(resolveClose))
  await rm(temporary, { recursive: true, force: true })
}
