import { describe, expect, it, vi } from 'vitest'

vi.mock('@tauri-apps/api/core', () => ({ invoke: vi.fn() }))
import { createTauriApi } from './tauri-api'
import type { LightGroup, SmartHomeApi } from '../shared/types'

const group: LightGroup = { id: 'g1', roomId: 'room-7', name: 'Trilho', memberIds: ['a', 'b'] }

describe('Tauri window.api adapter', () => {
  it('keeps every method name of the window.api contract', () => {
    const names: (keyof SmartHomeApi)[] = [
      'fitWindow', 'getRooms', 'sendCommand', 'getLaunchAtLogin', 'setLaunchAtLogin', 'getSetupStatus',
      'beginSmartLifeLogin', 'reconnectSmartLife', 'discoverDevices', 'saveSetup', 'setSyncGuard',
      'getGroupSetup', 'saveLightGroups', 'saveHomeEdits'
    ]
    expect(Object.keys(createTauriApi(vi.fn())).sort()).toEqual([...names].sort())
  })

  it('maps each method to its command and arguments', async () => {
    const call = vi.fn().mockResolvedValue(undefined)
    const api = createTauriApi(call)
    api.fitWindow!(700)
    await api.getRooms()
    await api.sendCommand({ kind: 'light.power', deviceId: 'light-1', on: true })
    await api.getLaunchAtLogin()
    await api.setLaunchAtLogin(true)
    await api.getSetupStatus()
    await api.beginSmartLifeLogin('code')
    await api.reconnectSmartLife()
    await api.discoverDevices()
    await api.saveSetup({ 'ac-1': 'room-7' }, [group])
    await api.setSyncGuard(false)
    await api.getGroupSetup()
    await api.saveLightGroups([group])
    await api.saveHomeEdits({ a: 'room-7' }, { a: 'Mesa' }, [group])
    expect(call.mock.calls).toEqual([
      ['fit_window', { contentHeight: 700 }],
      ['get_rooms', undefined],
      ['send_command', { command: { kind: 'light.power', deviceId: 'light-1', on: true } }],
      ['get_launch_at_login', undefined],
      ['set_launch_at_login', { enabled: true }],
      ['get_setup_status', undefined],
      ['begin_smart_life_login', { userCode: 'code' }],
      ['reconnect_smart_life', undefined],
      ['discover_devices', undefined],
      ['save_setup', { acRoomIds: { 'ac-1': 'room-7' }, groups: [group] }],
      ['set_sync_guard', { enabled: false }],
      ['get_group_setup', undefined],
      ['save_light_groups', { groups: [group] }],
      ['save_home_edits', { assignments: { a: 'room-7' }, names: { a: 'Mesa' }, groups: [group] }]
    ])
  })

  it.each(['Falha em: Office_1', 'Sem energia: Office_1', 'O ar está desligado. Ligue primeiro.'])(
    'passes the backend message %s through as an Error', async message => {
      const api = createTauriApi(vi.fn().mockRejectedValue(message))
      await expect(api.sendCommand({ kind: 'ac.power', deviceId: 'ac-1', on: true })).rejects.toMatchObject({ message })
    })

  it('never throws from fitWindow when the command fails', async () => {
    const api = createTauriApi(vi.fn().mockRejectedValue('no window'))
    expect(() => api.fitWindow!(640)).not.toThrow()
    await Promise.resolve()
  })
})
