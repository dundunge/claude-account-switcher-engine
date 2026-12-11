const test = require('node:test')
const assert = require('node:assert/strict')
const vm = require('node:vm')
const fs = require('node:fs')
const path = require('node:path')

const settings = fs.readFileSync(path.join(__dirname, '..', 'ui/settings.js'), 'utf8')
const piece = settings.slice(settings.indexOf('let relaunchSeq'), settings.indexOf('const VIEWS = {'))

// The switch's own handler, with every answer held until the test lets it go.
function harness () {
  const pending = []
  const calls = []
  const scope = vm.createContext({
    T: { settings: { restoreAfterClaudeUpdate: true } },
    tr: (zh, en) => en,
    toast: (...args) => calls.push(['toast', ...args]),
    render: () => calls.push(['render']),
    api: { setUpdateRelaunchRestore: (on, seq) => new Promise(resolve => pending.push({ on, seq, resolve })) },
    toggle: (label, on, onchange) => ({ label, on, onchange, isConnected: true })
  })
  vm.runInContext(piece, scope)
  const sw = vm.runInContext('updateRelaunchToggle()', scope)
  return { scope, sw, pending, calls }
}

test('an answer overtaken by a later click is ignored', async () => {
  const h = harness()
  const first = h.sw.onchange(false)
  const second = h.sw.onchange(true)
  assert.ok(h.pending[1].seq > h.pending[0].seq, 'the backend sees the clicks in order')
  assert.ok(h.pending[0].seq >= Date.now() - 1000, 'and a reopened window still counts upward')
  h.pending[1].resolve({ restoreAfterClaudeUpdate: true })
  assert.equal(await second, true)
  h.pending[0].resolve({ restoreAfterClaudeUpdate: false })
  assert.equal(await first, undefined, 'the stale answer leaves the switch alone')
  assert.equal(h.scope.T.settings.restoreAfterClaudeUpdate, true)
})

test('a save that outlives its switch repaints the page from the saved state', async () => {
  const h = harness()
  const saving = h.sw.onchange(false)
  h.sw.isConnected = false
  h.scope.T.settings = { restoreAfterClaudeUpdate: true }
  h.pending[0].resolve({ restoreAfterClaudeUpdate: false })
  assert.equal(await saving, false)
  assert.equal(h.scope.T.settings.restoreAfterClaudeUpdate, false)
  assert.deepEqual(h.calls, [['render']])
})

test('a failed save keeps the stored state and says why', async () => {
  const h = harness()
  const saving = h.sw.onchange(false)
  h.pending[0].resolve({ error: 'disk full' })
  assert.equal(await saving, true)
  assert.equal(h.scope.T.settings.restoreAfterClaudeUpdate, true)
  assert.deepEqual(h.calls, [['toast', 'disk full', 'error']])
})
