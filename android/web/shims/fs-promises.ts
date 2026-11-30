// `fs/promises` for the Android build: the promise half of shims/fs.ts under its own module name.
import { promises } from './fs'

export const {
  stat,
  lstat,
  access,
  readdir,
  readFile,
  writeFile,
  appendFile,
  mkdir,
  mkdtemp,
  rm,
  rmdir,
  unlink,
  rename,
  copyFile,
  cp,
  utimes,
  realpath,
  chmod,
  truncate,
  open
} = promises
export default promises
