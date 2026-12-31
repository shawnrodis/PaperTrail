; PaperTrail — Flutter installer (NSIS 3.x)
; Per-user install — no administrator rights required.
; Installs to %LOCALAPPDATA%\PaperTrail and creates an
; Add/Remove Programs entry. Adapted from the File Namer AI
; installer: the exe plus flutter_windows.dll, plugin DLLs, the
; Rust core DLL (papertrail_core.dll), the fonts/ folder (Noto
; script fonts + Liberation Serif/Mono), and the data/ folder must
; all be installed together. No right-click menu (unlike File
; Namer AI) — PaperTrail is opened first, then given a PDF.

!define APP_NAME "PaperTrail"
!define APP_VERSION "0.3.0"
; Build stamp (git sha) passed by CI: makensis /DBUILD_STAMP=<sha>.
; version.txt carries it so a same-version patch mark names
; the exact build, not only a second-resolution compile time
; in the runner timezone.
!ifndef BUILD_STAMP
  !define BUILD_STAMP "dev"
!endif
!define APP_PUBLISHER "Shawn Rodis"
!define APP_URL "https://github.com/shawnrodis/PaperTrail"

Name "${APP_NAME} ${APP_VERSION}"
; Version info on the installer exe itself: an unsigned
; installer with no CompanyName/ProductName/FileVersion is
; a Defender/SmartScreen false-positive shape.
VIProductVersion "0.3.0.0"
VIAddVersionKey "CompanyName" "${APP_PUBLISHER}"
VIAddVersionKey "FileDescription" "PaperTrail installer"
VIAddVersionKey "FileVersion" "${APP_VERSION}"
VIAddVersionKey "InternalName" "PaperTrail-Setup"
VIAddVersionKey "LegalCopyright" "Copyright (c) ${APP_PUBLISHER}"
VIAddVersionKey "OriginalFilename" "PaperTrail-Setup-v${APP_VERSION}.exe"
VIAddVersionKey "ProductName" "${APP_NAME}"
VIAddVersionKey "ProductVersion" "${APP_VERSION}"
OutFile "PaperTrail-Setup-v${APP_VERSION}.exe"
InstallDir "$LOCALAPPDATA\PaperTrail"
RequestExecutionLevel user
ShowInstDetails show
; Non-solid LZMA: each file compressed separately. Solid
; was ~1.3 MB smaller overall, but one changed file
; recompressed the whole stream, so a bsdiff delta between
; releases was bigger than the full installer (measured
; 81.9 MB delta vs 81.5 MB full, 2026-12-31). Non-solid
; keeps unchanged files (fonts, pdfium, onnxruntime,
; flutter_windows.dll) byte-identical between builds, so
; the delta update is ~7 MB instead of ~82 MB.
SetCompressor lzma

!include "MUI2.nsh"
!include "LogicLib.nsh"
!include "Sections.nsh"
!define MUI_ABORTWARNING
; Backgroundless Windows icon, once assets\PaperTrail.ico exists
; (icon mockups are still in assets\icon-mockups). The guard keeps
; the installer buildable before the final icon lands.
!if /FileExists "..\assets\PaperTrail.ico"
  !define MUI_ICON "..\assets\PaperTrail.ico"
  !define MUI_UNICON "..\assets\PaperTrail.ico"
!endif
!insertmacro MUI_PAGE_WELCOME
!insertmacro MUI_PAGE_DIRECTORY
!insertmacro MUI_PAGE_COMPONENTS
!insertmacro MUI_PAGE_INSTFILES
!define MUI_FINISHPAGE_RUN "$INSTDIR\papertrail_flutter.exe"
!define MUI_FINISHPAGE_RUN_TEXT "Launch PaperTrail"
!insertmacro MUI_PAGE_FINISH
!insertmacro MUI_UNPAGE_CONFIRM
!insertmacro MUI_UNPAGE_INSTFILES
!insertmacro MUI_LANGUAGE "English"

Section "PaperTrail" SecApp
  SectionIn RO  ; required — cannot be unchecked
  SetOutPath "$INSTDIR"
  ; A still-running instance (or antivirus) can lock the
  ; core DLL/exe so File silently keeps the old binary --
  ; seed 14378 updated the UI but not papertrail_core.dll.
  ; Windows allows renaming a loaded DLL/exe, so move the
  ; old binaries aside first, then extract fresh copies.
  Delete "$INSTDIR\papertrail_core.dll.old"
  Delete "$INSTDIR\papertrail_flutter.exe.old"
  Delete "$INSTDIR\flutter_windows.dll.old"
  Delete "$INSTDIR\PaperTrailUpdateHelper.exe.old"
  Rename "$INSTDIR\papertrail_core.dll" "$INSTDIR\papertrail_core.dll.old"
  Rename "$INSTDIR\papertrail_flutter.exe" "$INSTDIR\papertrail_flutter.exe.old"
  Rename "$INSTDIR\flutter_windows.dll" "$INSTDIR\flutter_windows.dll.old"
  Delete "$INSTDIR\PaperTrailUpdateHelper.exe.old"
  Rename "$INSTDIR\PaperTrailUpdateHelper.exe" "$INSTDIR\PaperTrailUpdateHelper.exe.old"
  Delete "$INSTDIR\pt_update_helper.exe"
  Rename "$INSTDIR\data\app.so" "$INSTDIR\data\app.so.old"
  ; All files from the Flutter Windows Release folder, including
  ; data/ and papertrail_core.dll (the workflow copies it in and
  ; fails the build if it is missing).
  File /r "staging\*.*"
  Delete "$INSTDIR\papertrail_core.dll.old"
  Delete "$INSTDIR\papertrail_flutter.exe.old"
  Delete "$INSTDIR\flutter_windows.dll.old"
  Delete "$INSTDIR\data\app.so.old"
  WriteUninstaller "$INSTDIR\Uninstall.exe"
  ; Build marker the updater uses to prove a new build landed
  ; (version + build stamp + compile date/time). The helper
  ; clears it before installing, so a recreated mark proves
  ; the install even when reinstalling the identical build.
  FileOpen $0 "$INSTDIR\version.txt" w
  FileWrite $0 "${APP_VERSION} ${BUILD_STAMP} ${__DATE__} ${__TIME__}"
  FileClose $0

  ; Add/Remove Programs entry (per-user).
  WriteRegStr HKCU "Software\Microsoft\Windows\CurrentVersion\Uninstall\PaperTrail" "DisplayName" "${APP_NAME}"
  WriteRegStr HKCU "Software\Microsoft\Windows\CurrentVersion\Uninstall\PaperTrail" "DisplayVersion" "${APP_VERSION}"
  WriteRegStr HKCU "Software\Microsoft\Windows\CurrentVersion\Uninstall\PaperTrail" "Publisher" "${APP_PUBLISHER}"
  WriteRegStr HKCU "Software\Microsoft\Windows\CurrentVersion\Uninstall\PaperTrail" "URLInfoAbout" "${APP_URL}"
  WriteRegStr HKCU "Software\Microsoft\Windows\CurrentVersion\Uninstall\PaperTrail" "UninstallString" "$\"$INSTDIR\Uninstall.exe$\""
  WriteRegStr HKCU "Software\Microsoft\Windows\CurrentVersion\Uninstall\PaperTrail" "DisplayIcon" "$INSTDIR\papertrail_flutter.exe"
  WriteRegDWORD HKCU "Software\Microsoft\Windows\CurrentVersion\Uninstall\PaperTrail" "EstimatedSize" 145000

  ; No autostart: PaperTrail never writes a Run value or
  ; Startup shortcut. Remove any legacy Run value so an old
  ; build's persistence cannot linger.
  DeleteRegValue HKCU "Software\Microsoft\Windows\CurrentVersion\Run" "PaperTrail"
  DeleteRegValue HKCU "Software\Microsoft\Windows\CurrentVersion\Run" "papertrail_flutter"

  ; Start Menu shortcuts (per-user).
  CreateDirectory "$SMPROGRAMS\PaperTrail"
  CreateShortcut "$SMPROGRAMS\PaperTrail\PaperTrail.lnk" "$INSTDIR\papertrail_flutter.exe"
  CreateShortcut "$SMPROGRAMS\PaperTrail\Uninstall.lnk" "$INSTDIR\Uninstall.exe"
SectionEnd

Section "Desktop Icon" SecDesktop
  CreateShortcut "$DESKTOP\PaperTrail.lnk" "$INSTDIR\papertrail_flutter.exe"
SectionEnd

; Silent installs are the in-app auto-update (the app downloads
; this installer, runs it with /S into the current install
; folder, and relaunches — same pattern as File Namer AI). A
; silent update must not recreate a desktop icon the user chose
; not to have, so the Desktop Icon section is unselected in
; silent mode; the GUI default (checked) is unchanged.
Function .onInit
  ; One installer at a time: concurrent silent self-updates
  ; racing the exe swap can leave no exe behind.
  System::Call 'kernel32::CreateMutex(p 0, i 0, t "PaperTrail.Installer") p .r0'
  System::Call 'kernel32::GetLastError() i .r1'
  StrCmp $1 183 0 mutex_done
    Abort
  mutex_done:
  ${If} ${Silent}
    SectionSetFlags ${SecDesktop} 0
  ${EndIf}
FunctionEnd

!insertmacro MUI_FUNCTION_DESCRIPTION_BEGIN
  !insertmacro MUI_DESCRIPTION_TEXT ${SecApp} "Installs the application and adds Start Menu shortcuts."
  !insertmacro MUI_DESCRIPTION_TEXT ${SecDesktop} "Adds a PaperTrail icon to your desktop."
!insertmacro MUI_FUNCTION_DESCRIPTION_END

Section "Uninstall"
  Delete "$INSTDIR\papertrail_flutter.exe"
  Delete "$INSTDIR\papertrail_core.dll"
  Delete "$INSTDIR\pdfium.dll"
  Delete "$INSTDIR\PDFium-LICENSE.txt"
  Delete "$INSTDIR\flutter_windows.dll"
  Delete "$INSTDIR\*.dll"
  Delete "$INSTDIR\Uninstall.exe"
  Delete "$INSTDIR\version.txt"
  RMDir /r "$INSTDIR\data"
  RMDir /r "$INSTDIR\fonts"
  RMDir "$INSTDIR"

  DeleteRegKey HKCU "Software\Microsoft\Windows\CurrentVersion\Uninstall\PaperTrail"
  DeleteRegValue HKCU "Software\Microsoft\Windows\CurrentVersion\Run" "PaperTrail"
  DeleteRegValue HKCU "Software\Microsoft\Windows\CurrentVersion\Run" "papertrail_flutter"

  Delete "$SMPROGRAMS\PaperTrail\PaperTrail.lnk"
  Delete "$SMPROGRAMS\PaperTrail\Uninstall.lnk"
  RMDir "$SMPROGRAMS\PaperTrail"

  Delete "$DESKTOP\PaperTrail.lnk"
SectionEnd
