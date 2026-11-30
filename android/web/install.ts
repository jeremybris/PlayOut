// Puts PlayOut's API on window.playout, where the renderer looks for it (on Windows the preload script does this).
import { createAndroidApi } from './backend'
import { native } from './backend/native'

const w = window as unknown as Record<string, unknown>
w['__PLAYOUT_ANDROID__'] = true
w['playout'] = createAndroidApi()

// Android's Back button and a controller's B are the renderer's Back (Escape); the shell asks before it leaves.
native.on('back', () => {
  const init = { key: 'Escape', code: 'Escape', bubbles: true, cancelable: true }
  const target = document.activeElement ?? document.body
  target.dispatchEvent(new KeyboardEvent('keydown', init))
  target.dispatchEvent(new KeyboardEvent('keyup', init))
})
