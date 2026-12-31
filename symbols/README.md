# Debug symbols

One folder per published Windows version. `playout-pdb.zip` holds `playout.pdb`, which turns the addresses in
`logs\freeze.log` (and in crash dumps) into function names. PlayOut itself does not need it.

A PDB only fits the exact `PlayOut.exe` it was built with, so use the folder of the version that froze: building the
same source again may give a program whose addresses differ. To read a log, put the unpacked `playout.pdb` beside that
version's `PlayOut.exe` and open the program in WinDbg or another tool that reads PDB files.

| Version | SHA-256 of `PlayOut.exe` |
| --- | --- |
| 0.9.139 | `cd4d3f93f9296c06bb5fd7d680f422085e3105c23f55ce38df521088c116aa78` |

The Windows user name in the build paths is replaced with `build`, a word of the same length; nothing else is changed.
