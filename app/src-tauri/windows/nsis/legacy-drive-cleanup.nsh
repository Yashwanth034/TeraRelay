!define TERARELAY_LEGACY_EXPLORER_CLSID "{3F1DA139-ED78-4BD2-9C96-EBF7981E5E4B}"

; Remove only the obsolete Explorer namespace registration left by older builds.
; Do not touch %USERPROFILE%\TeraRelay Drive or unregister Cloud Files: those
; locations may still contain hydrated files or offline-only placeholders.
!macro TR_REMOVE_LEGACY_EXPLORER_ENTRY
  DeleteRegKey HKCU "Software\Microsoft\Windows\CurrentVersion\Explorer\Desktop\NameSpace\${TERARELAY_LEGACY_EXPLORER_CLSID}"
  DeleteRegValue HKCU "Software\Microsoft\Windows\CurrentVersion\Explorer\HideDesktopIcons\NewStartPanel" "${TERARELAY_LEGACY_EXPLORER_CLSID}"
  DeleteRegKey HKCU "Software\Classes\CLSID\${TERARELAY_LEGACY_EXPLORER_CLSID}"
  System::Call 'shell32::SHChangeNotify(i 0x08000000, i 0, p 0, p 0)'
!macroend

!macro NSIS_HOOK_POSTINSTALL
  !insertmacro TR_REMOVE_LEGACY_EXPLORER_ENTRY
!macroend

!macro NSIS_HOOK_PREUNINSTALL
  !insertmacro TR_REMOVE_LEGACY_EXPLORER_ENTRY
!macroend
