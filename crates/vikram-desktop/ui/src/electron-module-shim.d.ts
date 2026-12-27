// The Electron runtime is not a dependency of this Tauri-port copy of the UI;
// app modules only import plain helpers/types from ../electron/*.
declare module 'electron' {
  type Any = any
  export type app = Any; export const app: Any
  export type App = Any; export const App: Any
  export type autoUpdater = Any; export const autoUpdater: Any
  export type BrowserWindow = Any; export const BrowserWindow: Any
  export type BrowserWindowConstructorOptions = Any
  export type Clipboard = Any; export const clipboard: Any; export const Clipboard: Any
  export type contextBridge = Any; export const contextBridge: Any
  export type Cookie = Any
  export type CookiesGetFilter = Any
  export type CookiesSetDetails = Any
  export type desktopCapturer = Any; export const desktopCapturer: Any
  export type Details = Any
  export type dialog = Any; export const dialog: Any
  export type Dialog = Any; export const Dialog: Any
  export type ipcMain = Any; export const ipcMain: Any
  export type IpcMain = Any
  export type IpcMainEvent = Any
  export type IpcMainInvokeEvent = Any
  export type ipcRenderer = Any; export const ipcRenderer: Any
  export type Menu = Any; export const Menu: Any
  export type MenuItemConstructorOptions = Any
  export type MessageBoxOptions = Any
  export type nativeImage = Any; export const nativeImage: Any
  export type net = Any; export const net: Any
  export type Notification = Any; export const Notification: Any
  export type OpenDialogOptions = Any
  export type powerMonitor = Any; export const powerMonitor: Any
  export type Rectangle = Any
  export type RelaunchOptions = Any
  export type screen = Any; export const screen: Any
  export type session = Any; export const session: Any
  export type Session = Any
  export type shell = Any; export const shell: Any
  export type Shell = Any
  export type ShortcutDetails = Any
  export type systemPreferences = Any; export const systemPreferences: Any
  export type Tray = Any; export const Tray: Any
  export type webContents = Any; export const webContents: Any
  export type WebContents = Any
  export type webFrame = Any; export const webFrame: Any
  export type webUtils = Any; export const webUtils: Any
  export type FilesystemPermissionRequest = Any
  export type MediaAccessPermissionRequest = Any
  export type OpenExternalPermissionRequest = Any
  export type PermissionRequest = Any
  const electron: Any
  export default electron
}
