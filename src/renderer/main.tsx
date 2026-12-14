import React from 'react'
import { createRoot } from 'react-dom/client'
import { DotLottie } from '@lottiefiles/dotlottie-web'
import lottieWasm from '@lottiefiles/dotlottie-web/dotlottie-player.wasm?url'
import { App } from './App'
import { createFixtureApi } from './fixtures'
import { createTauriApi, insideTauri } from './tauri-api'
import type { SmartHomeApi } from '../shared/types'
import './style.css'

declare global {
  interface Window { api?: SmartHomeApi }
}

// The player otherwise downloads its WebAssembly from a public CDN at run time; ship it with the app.
DotLottie.setWasmUrl(lottieWasm)

if (!window.api && insideTauri()) window.api = createTauriApi()

const fixture = new URLSearchParams(location.search).get('fixture')
if (fixture === 'house' || fixture === 'house10' || fixture === 'empty' || !window.api) document.body.classList.add('fixtureMode')
// The real window is opaque and paints the same wallpaper the fixture shows (#83).
else document.body.classList.add('windowBackdrop')
const api = fixture === 'house' || fixture === 'house10' || fixture === 'empty'
  ? createFixtureApi(fixture)
  : window.api ?? createFixtureApi('house')

createRoot(document.getElementById('root')!).render(<React.StrictMode><App api={api} /></React.StrictMode>)

const syncHidden = (): void => { document.body.classList.toggle('hidden', document.hidden) }
syncHidden()
document.addEventListener('visibilitychange', syncHidden)
