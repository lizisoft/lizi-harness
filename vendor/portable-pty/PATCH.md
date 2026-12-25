# Local Windows ConPTY fix

This directory contains the library source and MIT license from portable-pty 0.9.0
(wezterm/wezterm commit `f8921727a11b9f8b073e8c24821d72fd41283500`, subdirectory `pty`).
The crates.io archive has SHA-256 `b4a596a2b3d2752d94f51fac2d4a96737b8705dddd311a32b9af47211f08671e`.
The manifest uses the published filedescriptor dependency. Examples and dev dependencies are omitted.

The only library change is in `src/win/psuedocon.rs`. Lizi does not display a
parent terminal, so CreatePseudoConsole must start without INHERIT_CURSOR.
If the owner exits before replying to the cursor query on Windows 10, conhost
can spin on a closed input pipe. Keep the resize and input flags unchanged.
When updating the dependency, run the Windows interrupted-start regression
and verify interactive input, immediate stop and process-tree cleanup before
removing the workspace patch.
