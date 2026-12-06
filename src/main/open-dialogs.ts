// Native file pickers open on PlayOut's windows: the main window's page is never unloaded (window-park.ts) while one
// is open, since its answer goes back to that page.
import {
  dialog,
  type BaseWindow,
  type OpenDialogOptions,
  type OpenDialogReturnValue
} from 'electron'

let open = 0

/** How many native dialogs PlayOut has open now. */
export function openDialogCount(): number {
  return open
}

/** Count `dialog` as open until it settles. */
export async function trackDialog<T>(shown: Promise<T>): Promise<T> {
  open++
  try {
    return await shown
  } finally {
    open = Math.max(0, open - 1)
  }
}

/** dialog.showOpenDialog, counted while it is open. */
export function showOpenDialog(
  ...args: [BaseWindow, OpenDialogOptions] | [OpenDialogOptions]
): Promise<OpenDialogReturnValue> {
  return trackDialog(
    args.length === 2 ? dialog.showOpenDialog(args[0], args[1]) : dialog.showOpenDialog(args[0])
  )
}
