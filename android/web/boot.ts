// Entry of PlayOut for Android's page. Order matters: Node's globals first (the main-process modules read them when
// they are evaluated), then window.playout (renderer api/client.ts picks it up when it is evaluated), then the
// renderer itself, unchanged.
import './shims/globals'
import './install'
import './pads'
import './android.css'
import '@renderer/main'
