import { test } from 'node:test'
import assert from 'node:assert/strict'
import { useResource, diffFields } from '../src/composables/useResource.ts'

interface Profile {
  outputs: Array<{ dac: number; role: string; enabled: boolean }>
}

function server(initial: Profile): Profile {
  return initial
}

test('dirty is field-level, not a JSON boolean', () => {
  const serverValue = server({ outputs: [{ dac: 1, role: 'L', enabled: true }] })
  const r = useResource<Profile>({
    read: async () => serverValue,
    write: async (draft) => { Object.assign(serverValue, draft) }
  })
  return r.load().then(() => {
    assert.deepEqual(r.dirty.value, [])
    r.draft.value!.outputs[0].role = 'R'
    assert.deepEqual(r.dirty.value, [{ path: 'outputs[0].role', from: 'L', to: 'R' }])
  })
})

test('commit writes, reads back and clears dirty when the daemon echoes the value', async () => {
  let serverValue = server({ outputs: [{ dac: 1, role: 'L', enabled: true }] })
  const r = useResource<Profile>({
    read: async () => structuredClone(serverValue),
    write: async (draft) => { serverValue = structuredClone(draft) }
  })
  await r.load()
  r.draft.value!.outputs[0].role = 'R'
  const result = await r.commit()
  assert.equal(result.ok, true)
  assert.deepEqual(result.mismatch, [])
  assert.deepEqual(r.dirty.value, [])
  assert.equal(r.data.value!.outputs[0].role, 'R')
})

test('commit reports field-level mismatch when readback differs', async () => {
  const r = useResource<Profile>({
    read: async () => ({ outputs: [{ dac: 1, role: 'L', enabled: true }] }),
    write: async () => { /* daemon accepts but does not apply */ }
  })
  await r.load()
  r.draft.value!.outputs[0].role = 'R'
  const result = await r.commit()
  assert.equal(result.ok, false)
  assert.deepEqual(result.mismatch, [{ path: 'outputs[0].role', from: 'R', to: 'L' }])
})

test('commit surfaces daemon code + message verbatim', async () => {
  const r = useResource<Profile>({
    read: async () => ({ outputs: [] }),
    write: async () => { throw { code: 'forbidden', message: 'CSRF header missing' } }
  })
  await r.load()
  r.draft.value = { outputs: [{ dac: 1, role: 'L', enabled: true }] }
  const result = await r.commit()
  assert.equal(result.ok, false)
  assert.deepEqual(result.error, { code: 'forbidden', message: 'CSRF header missing' })
})

test('rollback restores the last server truth', async () => {
  const r = useResource<Profile>({
    read: async () => ({ outputs: [{ dac: 1, role: 'L', enabled: true }] }),
    write: async () => {}
  })
  await r.load()
  r.draft.value!.outputs[0].role = 'R'
  r.rollback()
  assert.deepEqual(r.dirty.value, [])
  assert.equal(r.draft.value!.outputs[0].role, 'L')
})

test('diffFields handles arrays, missing keys and null', () => {
  assert.deepEqual(diffFields({ a: 1 }, { a: 1 }), [])
  assert.deepEqual(diffFields({ a: [1, 2] }, { a: [1] }), [{ path: 'a[1]', from: 2, to: undefined }])
  assert.deepEqual(diffFields({ a: null }, { a: 0 }), [{ path: 'a', from: null, to: 0 }])
})
