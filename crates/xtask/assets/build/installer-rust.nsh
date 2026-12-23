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

; The old version is removed by its own uninstaller, and those up to 0.9.137 delete every folder they do not know, a roms
; folder among them. So this version's uninstaller takes its place first. PlayOut no longer runs by then.
!macro playoutRenewOldUninstaller _ROOT
  Push $R0
  ReadRegStr $R0 ${_ROOT} "${INSTALL_REGISTRY_KEY}" InstallLocation
  ${If} $R0 != ""
  ${AndIf} ${FileExists} "$R0\${UNINSTALL_FILENAME}"
    ClearErrors
    SetFileAttributes "$R0\${UNINSTALL_FILENAME}" NORMAL
    ClearErrors
    SetOverwrite try
    File "/oname=$R0\${UNINSTALL_FILENAME}" "${UNINSTALLER_OUT_FILE}"
    SetOverwrite on
    ${If} ${Errors}
      ; Nothing was changed yet.
      MessageBox MB_OK|MB_ICONEXCLAMATION|MB_TOPMOST|MB_SETFOREGROUND "PlayOut could not be updated: $R0\${UNINSTALL_FILENAME} cannot be replaced. Close any PlayOut uninstaller and try again." /SD IDOK
      SetErrorLevel 2
      Quit
    ${EndIf}
  ${EndIf}
  ClearErrors
  Pop $R0
!macroend

; Used in place of electron-builder's check, by the installer and the uninstaller.
!macro customCheckAppRunning
  !ifdef BUILD_UNINSTALLER
    ; The "Only for me / Anyone" page has read the folder from the registry again.
    !insertmacro playoutUseStartFolder
  !endif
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

  !ifndef BUILD_UNINSTALLER
    !insertmacro playoutRenewOldUninstaller SHELL_CONTEXT
    !insertmacro playoutRenewOldUninstaller HKCU
  !endif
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

; ---- Updating from 0.9.137 or older ------------------------------------------------------------------------------
; Those versions need a fresh installation. They cannot show a message of their own (they only show the version text of
; latest.yml: FRESH_INSTALL_NOTE in crates/xtask/src/dist.rs), so the installer they start says it: OK removes the old
; version and installs this one, with the user's data kept; Cancel starts the old version again. Only for an update
; those versions started (--updated), never for a later version or an installer run by hand.
!define PLAYOUT_LAST_OLD_VERSION "0.9.137"
!ifndef BUILD_UNINSTALLER
  !include "WordFunc.nsh"

  !macro playoutFreshInstallPrompt
    ; Installing for all users: the administrator's part never gets to customCheckAppRunning.
    ; Not SHELL_CONTEXT: with both kinds installed it is this user's until the pages are over.
    ${If} ${UAC_IsInnerInstance}
      !insertmacro playoutRenewOldUninstaller HKLM
      !insertmacro playoutRenewOldUninstaller HKCU
    ${EndIf}
    ${If} ${isUpdated}
    ${AndIfNot} ${UAC_IsInnerInstance}
      Push $R0
      Push $R1
      Push $R2
      ReadRegStr $R0 SHELL_CONTEXT "${UNINSTALL_REGISTRY_KEY}" DisplayVersion
      ${If} $R0 != ""
        ${VersionCompare} "$R0" "${PLAYOUT_LAST_OLD_VERSION}" $R1
        ; 1: the installed one is newer.
        ${If} $R1 != 1
          ; $LANGUAGE is a Spanish one: 0x0A in its low byte.
          IntOp $R2 $LANGUAGE & 0x3FF
          ${If} $R2 == 10
            StrCpy $R2 "Esta actualización necesita una instalación nueva de PlayOut, porque tienes PlayOut $R0. Esto solo se pide para la versión ${PLAYOUT_LAST_OLD_VERSION} y anteriores.$\r$\n$\r$\nElige Aceptar para quitar la versión anterior e instalar PlayOut ${VERSION} desde cero. Tu biblioteca, tus ajustes y tus carpetas Emulation y roms se conservan.$\r$\n$\r$\nElige Cancelar para seguir con PlayOut $R0."
          ${Else}
            StrCpy $R2 "This update needs a fresh installation of PlayOut, because you have PlayOut $R0. This is only asked for version ${PLAYOUT_LAST_OLD_VERSION} and older.$\r$\n$\r$\nChoose OK to remove the old version and install PlayOut ${VERSION} fresh. Your library, settings, and Emulation and roms folders are kept.$\r$\n$\r$\nChoose Cancel to stay on PlayOut $R0."
          ${EndIf}
          ; No /SD: an update is silent, and this is to be seen all the same.
          MessageBox MB_OKCANCEL|MB_ICONINFORMATION|MB_TOPMOST|MB_SETFOREGROUND "$R2" IDOK playoutFreshInstall
            ; The old PlayOut is closing (for a minute at most): start it again when it is gone.
            StrCpy $R1 0
            ${Do}
              !insertmacro playoutIsRunning $R0
              ${If} $R0 == 0
              ${OrIf} $R1 >= 280
                ${ExitDo}
              ${EndIf}
              Sleep 250
              IntOp $R1 $R1 + 1
            ${Loop}
            ${If} ${FileExists} "$INSTDIR\${APP_EXECUTABLE_FILENAME}"
              SetOutPath "$INSTDIR"
              Exec '"$INSTDIR\${APP_EXECUTABLE_FILENAME}"'
            ${EndIf}
            SetErrorLevel 1
            Quit
          playoutFreshInstall:
        ${EndIf}
      ${EndIf}
      Pop $R2
      Pop $R1
      Pop $R0
    ${EndIf}
  !macroend
!endif

; The "Only for me / Anyone" page of the uninstaller: the answer is known when the folder is a registered one, and another
; answer would delete the registry entry of the other installation.
!ifdef BUILD_UNINSTALLER
  !macro customInstallMode
    ${If} $playoutOwnRoot == "HKLM"
      StrCpy $isForceMachineInstall "1"
    ${ElseIf} $playoutOwnRoot == "HKCU"
      StrCpy $isForceCurrentInstall "1"
    ${EndIf}
  !macroend
!endif

; ---- Uninstalling --------------------------------------------------------------------------------------------------
; A real uninstall deletes everything of PlayOut's, and asks whether the user's own data goes too. PlayOut does the
; deleting (crates/playout-core/src/uninstall): it knows what it made and changed, and never follows a junction. Never
; deleted: the Emulation folder and any roms folder.
!ifdef BUILD_UNINSTALLER
  Var playoutDeletePersonal
  Var playoutPersonalBox
  Var playoutSpanish
  ; The folder the uninstaller was started in.
  Var playoutStartFolder
  ; The folder of another, installed PlayOut: it uses the same data folder.
  Var playoutOtherInstall
  ; HKCU or HKLM: where the one to uninstall is registered. Empty: nowhere, it is a copy.
  Var playoutOwnRoot
  Var playoutCanClean

  !macro playoutFindLanguage
    StrCpy $playoutSpanish 0
    Push $R0
    IntOp $R0 $LANGUAGE & 0x3FF
    ${If} $R0 == 10
      StrCpy $playoutSpanish 1
    ${EndIf}
    Pop $R0
  !macroend

  ; The welcome page and, after it, the question.
  !macro customUnWelcomePage
    !insertmacro MUI_UNPAGE_WELCOME
    UninstPage custom un.playoutDataPage un.playoutDataPageLeave

    Function un.playoutDataPage
      ${If} ${isUpdated}
        Abort
      ${EndIf}
      !insertmacro playoutFindLanguage
      ${If} $playoutSpanish == 1
        !insertmacro MUI_HEADER_TEXT "Tus datos" "Elige qué se elimina con PlayOut."
      ${Else}
        !insertmacro MUI_HEADER_TEXT "Your data" "Choose what is deleted along with PlayOut."
      ${EndIf}
      nsDialogs::Create 1018
      Pop $0
      ${If} $0 == error
        Abort
      ${EndIf}
      ${If} $playoutSpanish == 1
        ${NSD_CreateLabel} 0 0 100% 34u "Se eliminará PlayOut y todo lo que descargó o configuró en este PC: emuladores, recompilaciones, mods de RV y mejoras, con las partidas guardadas y los archivos de juegos que haya en esas carpetas."
        Pop $0
        ${NSD_CreateLabel} 0 40u 100% 12u "Tus carpetas Emulation y roms nunca se eliminan."
        Pop $0
        ${NSD_CreateCheckbox} 0 62u 100% 12u "&Eliminar también mis datos personales"
        Pop $playoutPersonalBox
        ${NSD_CreateLabel} 12u 77u 95% 44u "Pestañas, favoritos, cambios en la biblioteca, ajustes, cuentas, tiempo de juego, imágenes y copias de partidas guardadas. Déjalo sin marcar para conservarlos para la próxima instalación."
        Pop $2
      ${Else}
        ${NSD_CreateLabel} 0 0 100% 34u "PlayOut and everything it downloaded or set up on this PC will be deleted: emulators, recompilations, VR mods and upgrades, with any saves and game files inside those folders."
        Pop $0
        ${NSD_CreateLabel} 0 40u 100% 12u "Your Emulation and roms folders are never deleted."
        Pop $0
        ${NSD_CreateCheckbox} 0 62u 100% 12u "&Also delete my personal data"
        Pop $playoutPersonalBox
        ${NSD_CreateLabel} 12u 77u 95% 44u "Tabs, favorites, library changes, settings, sign-ins, play time, artwork and save backups. Leave this unticked to keep them for the next installation."
        Pop $2
      ${EndIf}
      ; The folder, so that nobody deletes the wrong copy.
      StrCpy $1 $INSTDIR
      ${If} $playoutStartFolder != ""
        StrCpy $1 $playoutStartFolder
      ${EndIf}
      ${NSD_CreateLabel} 0 122u 100% 18u "$1"
      Pop $0
      ${If} $playoutOtherInstall != ""
        ; The personal data is the other one's too.
        EnableWindow $playoutPersonalBox 0
        ${If} $playoutSpanish == 1
          ${NSD_SetText} $2 "PlayOut también está instalado en $playoutOtherInstall, así que tus datos personales se conservan."
        ${Else}
          ${NSD_SetText} $2 "PlayOut is also installed in $playoutOtherInstall, so your personal data is kept."
        ${EndIf}
      ${EndIf}
      ${If} $playoutDeletePersonal == 1
        ${NSD_Check} $playoutPersonalBox
      ${EndIf}
      ; The next click deletes.
      GetDlgItem $0 $HWNDPARENT 1
      SendMessage $0 ${WM_SETTEXT} 0 "STR:$(^UninstallBtn)"
      nsDialogs::Show
    FunctionEnd

    Function un.playoutDataPageLeave
      ${NSD_GetState} $playoutPersonalBox $0
      ${If} $0 == ${BST_CHECKED}
        StrCpy $playoutDeletePersonal 1
      ${Else}
        StrCpy $playoutDeletePersonal 0
      ${EndIf}
    FunctionEnd
  !macroend

  ; Whether two folders are one, however they are spelled: a file made in the first is seen in the second. When neither
  ; can be written they count as two, which deletes less. _RETURN: 1 or 0.
  !macro playoutSameFolder _A _B _RETURN
    StrCpy ${_RETURN} 0
    ${If} "${_A}" == "${_B}"
      StrCpy ${_RETURN} 1
    ${Else}
      ClearErrors
      FileOpen $0 "${_A}\playout-uninstall.tmp" w
      ${IfNot} ${Errors}
        FileClose $0
        ${If} ${FileExists} "${_B}\playout-uninstall.tmp"
          StrCpy ${_RETURN} 1
        ${EndIf}
        Delete "${_A}\playout-uninstall.tmp"
      ${EndIf}
      ClearErrors
    ${EndIf}
  !macroend

  ; An installation of this user (HKCU) or of all users (HKLM): the one to uninstall, or another that is whole.
  !macro playoutLookAtInstall _ROOT
    ReadRegStr $R0 ${_ROOT} "${INSTALL_REGISTRY_KEY}" InstallLocation
    ${If} $R0 != ""
      !insertmacro playoutSameFolder "$OUTDIR" "$R0" $R1
      ${If} $R1 == 1
        StrCpy $playoutOwnRoot "${_ROOT}"
      ${ElseIf} ${FileExists} "$R0\${APP_EXECUTABLE_FILENAME}"
      ${AndIf} ${FileExists} "$R0\${UNINSTALL_FILENAME}"
        StrCpy $playoutOtherInstall $R0
      ${EndIf}
    ${EndIf}
    ClearErrors
  !macroend

  ; The registry names the folder PlayOut was installed to. The one to uninstall is the one whose uninstaller was started:
  ; the user may have moved PlayOut, or have a second copy. un.onInit made that folder the output folder before it read
  ; the registry.
  !macro customUnInit
    ${If} ${FileExists} "$OUTDIR\${APP_EXECUTABLE_FILENAME}"
    ${AndIf} ${FileExists} "$OUTDIR\${UNINSTALL_FILENAME}"
      StrCpy $playoutStartFolder $OUTDIR
      ${IfNot} ${isUpdated}
        !insertmacro playoutLookAtInstall HKCU
        !insertmacro playoutLookAtInstall HKLM
      ${EndIf}
      !insertmacro playoutUseStartFolder
    ${EndIf}
  !macroend

  !macro playoutUseStartFolder
    ${If} $playoutStartFolder != ""
      StrCpy $INSTDIR $playoutStartFolder
    ${EndIf}
  !macroend

  ; At the end of customRemoveFiles: the shortcuts and the registry entry are the other installation's, so the section
  ; ends here.
  !macro playoutKeepOtherInstall
    ${If} $playoutOtherInstall != ""
    ${AndIf} $playoutOwnRoot == ""
      Return
    ${EndIf}
  !macroend

  !macro customUnInstall
    !insertmacro playoutUseStartFolder
    ${IfNot} ${isUpdated}
      !insertmacro playoutFindLanguage
      StrCpy $R1 "--uninstall-cleanup --language=en"
      ${If} $playoutSpanish == 1
        StrCpy $R1 "--uninstall-cleanup --language=es"
      ${EndIf}
      ${If} $playoutOtherInstall != ""
        StrCpy $R1 "$R1 --only-this-copy"
        StrCpy $playoutDeletePersonal 0
      ${EndIf}
      ; An installation that was cut short may have left this uninstaller beside an older PlayOut, which does not know the
      ; clean-up and would open its window. $playoutCanClean: 0.9.138 or later.
      StrCpy $playoutCanClean 0
      ClearErrors
      GetDLLVersion "$INSTDIR\${APP_EXECUTABLE_FILENAME}" $R2 $R3
      ${IfNot} ${Errors}
        IntOp $R3 $R3 >> 16
        IntOp $R3 $R3 & 0xFFFF
        ${If} $R2 > 9
          StrCpy $playoutCanClean 1
        ${ElseIf} $R2 == 9
        ${AndIf} $R3 > 137
          StrCpy $playoutCanClean 1
        ${EndIf}
      ${EndIf}

      ; Without it PlayOut does nothing: the switch alone deletes nothing.
      System::Call 'kernel32::SetEnvironmentVariable(t "PLAYOUT_UNINSTALLING", t "1")'
      SetOutPath $TEMP

      ; A game or an emulator from the folders that go: the user closes it, or stops here with nothing deleted.
      ${DoWhile} $playoutCanClean == 1
        ClearErrors
        StrCpy $R0 ""
        ExecWait '"$INSTDIR\${APP_EXECUTABLE_FILENAME}" $R1 --check' $R0
        ${If} $R0 != 10
          ${ExitDo}
        ${EndIf}
        ${If} $playoutSpanish == 1
          StrCpy $R2 "Un juego o emulador de PlayOut sigue abierto. Ciérralo y elige Reintentar."
        ${Else}
          StrCpy $R2 "A game or emulator from PlayOut is still open. Close it, then choose Retry."
        ${EndIf}
        ${If} ${Cmd} `MessageBox MB_RETRYCANCEL|MB_ICONEXCLAMATION "$R2" /SD IDCANCEL IDCANCEL`
          SetErrorLevel 2
          Quit
        ${EndIf}
      ${Loop}

      ${If} $playoutDeletePersonal == 1
        StrCpy $R1 "$R1 --delete-personal-data"
      ${EndIf}
      ${If} ${Silent}
        StrCpy $R1 "$R1 --quiet"
      ${EndIf}
      ${If} $playoutSpanish == 1
        DetailPrint "Eliminando los archivos de PlayOut. Puede tardar unos minutos..."
      ${Else}
        DetailPrint "Deleting PlayOut's files. This can take a few minutes..."
      ${EndIf}
      ClearErrors
      StrCpy $R0 ""
      ${If} $playoutCanClean == 1
        ExecWait '"$INSTDIR\${APP_EXECUTABLE_FILENAME}" $R1' $R0
      ${EndIf}
      ; 0: done. 3: done, and PlayOut told what is left.
      ${If} $R0 != 0
      ${AndIf} $R0 != 3
        ${If} $playoutSpanish == 1
          StrCpy $R2 "PlayOut no pudo eliminar sus propias carpetas. El programa se desinstalará, pero lo que descargó sigue en $INSTDIR y en %APPDATA%\playout."
        ${Else}
          StrCpy $R2 "PlayOut could not delete its own folders. The program will be uninstalled, but what it downloaded stays in $INSTDIR and %APPDATA%\playout."
        ${EndIf}
        MessageBox MB_OK|MB_ICONEXCLAMATION "$R2" /SD IDOK
      ${EndIf}
      System::Call 'kernel32::SetEnvironmentVariable(t "PLAYOUT_UNINSTALLING", p 0)'
      ClearErrors
    ${EndIf}
  !macroend
!endif
