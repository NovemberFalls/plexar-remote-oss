; The installer's own name may hold an invitation. The app looks for one when it starts.
!macro NSIS_HOOK_POSTINSTALL
  ${If} $UpdateMode <> 1
    FileOpen $0 "$INSTDIR\installed-from.txt" w
    FileWrite $0 "$EXEFILE"
    FileClose $0
  ${EndIf}
!macroend

!macro NSIS_HOOK_PREUNINSTALL
  Delete "$INSTDIR\installed-from.txt"
!macroend
