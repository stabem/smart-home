import { invoke } from '@tauri-apps/api/core'
import type { SmartHomeApi } from '../shared/types'

type Invoke = <T>(command: string, args?: Record<string, unknown>) => Promise<T>

/** True inside the Tauri webview, false in a plain browser (fixture runs, Playwright). */
export function insideTauri(): boolean {
  return typeof window !== 'undefined' && '__TAURI_INTERNALS__' in window
}

/**
 * `window.api` for the Tauri shell. Method names are the IPC contract the renderer was written
 * against (`SmartHomeApi` in `src/shared/types.ts`); each one maps to the Rust command of the same name
 * in snake_case. A command that fails rejects with an `Error` carrying the backend's own message.
 */
export function createTauriApi(call: Invoke = invoke): SmartHomeApi {
  const run = async <T>(command: string, args?: Record<string, unknown>): Promise<T> => {
    try { return await call<T>(command, args) }
    catch (cause) {
      throw new Error(typeof cause === 'string' ? cause : cause instanceof Error ? cause.message : String(cause))
    }
  }
  return {
    fitWindow: (contentHeight) => { run('fit_window', { contentHeight }).catch(() => undefined) },
    getRooms: () => run('get_rooms'),
    sendCommand: (command) => run('send_command', { command }),
    getLaunchAtLogin: () => run('get_launch_at_login'),
    setLaunchAtLogin: (enabled) => run('set_launch_at_login', { enabled }),
    getSetupStatus: () => run('get_setup_status'),
    beginSmartLifeLogin: (userCode) => run('begin_smart_life_login', { userCode }),
    reconnectSmartLife: () => run('reconnect_smart_life'),
    discoverDevices: () => run('discover_devices'),
    saveSetup: (acRoomIds, groups) => run('save_setup', { acRoomIds, groups }),
    setSyncGuard: (enabled) => run('set_sync_guard', { enabled }),
    getGroupSetup: () => run('get_group_setup'),
    saveLightGroups: (groups) => run('save_light_groups', { groups }),
    saveHomeEdits: (assignments, names, groups) => run('save_home_edits', { assignments, names, groups })
  }
}
