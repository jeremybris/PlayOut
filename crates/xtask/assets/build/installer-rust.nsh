; The installer of the Rust version: build/installer.nsh, kept as it was, and what the Rust program needs besides
; (cargo xtask installer; PACKAGING.md, section 3).

!include "${__FILEDIR__}\installer.nsh"

; Whether PlayOut runs from the install folder: Windows lets nobody write to a program that runs, and answers "in use"
; (error 32). Any other refusal, such as a read-only file or a folder that needs an administrator, says nothing about it.
; electron-builder's own check does not find the Rust version: it counts processes in a way that fails when there is
; exactly one, and Electron always had several. _RETURN: 1 or 0.
!macro playoutIsRunning _RETURN
  Push $R2
  Push $R3
  ; GENERIC_WRITE, shared for everything, an existing file.
  System::Call 'kernel32::CreateFile(t "$INSTDIR\${APP_EXECUTABLE_FILENAME}", i 0x40000000, i 7, p 0, i 3, i 0, p 0) p .R2 ?e'
  Pop $R3
  ${If} $R2 P<> -1
    System::Call 'kernel32::CloseHandle(p R2)'
    StrCpy $R3 0
  ${EndIf}
  ${If} $R3 == 32
    StrCpy $R3 1
  ${Else}
    StrCpy $R3 0
  ${EndIf}
  ; _RETURN: any register but $R2 and $R3.
  StrCpy ${_RETURN} $R3
  Pop $R3
  Pop $R2
!macroend

; An installer started by hand tells the installed version's uninstaller so: that one is always started with --updated,
; as if PlayOut were closing by itself (electron-builder's uninstallOldVersion), and would wait for it in vain.
!ifndef BUILD_UNINSTALLER
  !macro preInit
    ${IfNot} ${isUpdated}
      System::Call 'kernel32::SetEnvironmentVariable(t "PLAYOUT_SETUP_BY_HAND", t "1")'
    ${EndIf}
  !macroend
!endif

; Used in place of electron-builder's check, by the installer and the uninstaller.
!macro customCheckAppRunning
  !insertmacro playoutIsRunning $R0
  ${If} $R0 == 1
    ${If} ${isUpdated}
      ; PlayOut started this installer and is closing: it saves first, for a minute at most (CLOSE_BACKSTOP_MS in
      ; crates/playout-core/src/main_process.rs).
      ; $R1: how many quarters of a second are over.
      ReadEnvStr $R1 PLAYOUT_SETUP_BY_HAND
      ${If} $R1 == "1"
        StrCpy $R1 272
      ${Else}
        StrCpy $R1 0
      ${EndIf}
      ${DoWhile} $R0 == 1
        ${If} $R1 >= 280
          ${ExitDo}
        ${EndIf}
        Sleep 250
        IntOp $R1 $R1 + 1
        !insertmacro playoutIsRunning $R0
      ${Loop}
    ${ElseIf} ${Cmd} `MessageBox MB_OKCANCEL|MB_ICONEXCLAMATION "$(appRunning)" /SD IDOK IDCANCEL`
      Quit
    ${EndIf}
  ${EndIf}

  ; End PlayOut if it still runs, and helpers of its resources folder. Emulators and games in the folders beside it
  ; are left alone: the installer does not touch those folders. The folder's name goes through the environment, where
  ; an apostrophe in it does no harm.
  DetailPrint "$(appClosing)"
  System::Call 'kernel32::SetEnvironmentVariable(t "PLAYOUT_INSTALL_DIR", t "$INSTDIR")'
  StrCpy $R1 0
  ${Do}
    nsExec::Exec `"$PowerShellPath" -NoProfile -NonInteractive -C "$$d = $$env:PLAYOUT_INSTALL_DIR; Get-CimInstance -ClassName Win32_Process | ? { $$_.ExecutablePath -and (($$_.ExecutablePath -eq ($$d + '\${APP_EXECUTABLE_FILENAME}')) -or $$_.ExecutablePath.StartsWith($$d + '\resources\', 'OrdinalIgnoreCase')) } | % { Stop-Process -Id $$_.ProcessId -Force }"`
    Pop $R0
    Sleep 300
    !insertmacro playoutIsRunning $R0
    ${If} $R0 == 0
      ${ExitDo}
    ${EndIf}
    ; PowerShell may be missing or not allowed.
    nsExec::Exec `"$CmdPath" /C taskkill /F /IM "${APP_EXECUTABLE_FILENAME}" /FI "USERNAME eq %USERNAME%"`
    Pop $R0
    Sleep 1000
    !insertmacro playoutIsRunning $R0
    ${If} $R0 == 0
      ${ExitDo}
    ${EndIf}
    IntOp $R1 $R1 + 1
    ${If} $R1 > 2
      ; Probably started as administrator: the user has to close it.
      ${If} ${Cmd} `MessageBox MB_RETRYCANCEL|MB_ICONEXCLAMATION "$(appCannotBeClosed)" /SD IDCANCEL IDCANCEL`
        SetErrorLevel 2
        Quit
      ${EndIf}
      StrCpy $R1 0
    ${EndIf}
  ${Loop}
!macroend

; Run right after the program's files are in the install folder.
!macro customFiles_x64
  ; An unpacked portable copy in the same folder has no uninstaller, so its marker file would stay, and the installed
  ; PlayOut would take itself for the portable one: no updates, no record of its folder (PORTABLE_MARKER in
  ; crates/playout-core/src/util/paths.rs).
  Delete "$INSTDIR\resources\portable.txt"

  ; PlayOut draws its interface with Microsoft's WebView2. Windows 11 has it and Windows 10 nearly always; the Electron
  ; version brought its own browser. The keys are those Microsoft names for this check (the first is in the 32-bit view).
  ${IfNot} ${Silent}
    Push $R0
    SetRegView 32
    ReadRegStr $R0 HKLM "Software\Microsoft\EdgeUpdate\Clients\{F3017226-FE2A-4295-8BDF-00C3A9A7E4C5}" "pv"
    ${If} $R0 == ""
    ${OrIf} $R0 == "0.0.0.0"
      ReadRegStr $R0 HKCU "Software\Microsoft\EdgeUpdate\Clients\{F3017226-FE2A-4295-8BDF-00C3A9A7E4C5}" "pv"
    ${EndIf}
    SetRegView 64
    ${If} $R0 == ""
    ${OrIf} $R0 == "0.0.0.0"
      MessageBox MB_YESNO|MB_ICONEXCLAMATION "PlayOut needs the Microsoft Edge WebView2 Runtime, and this PC does not have it.$\r$\n$\r$\nOpen Microsoft's download page now?" /SD IDNO IDNO +2
      ExecShell "open" "https://developer.microsoft.com/microsoft-edge/webview2/consumer"
    ${EndIf}
    Pop $R0
    ClearErrors
  ${EndIf}
!macroend
