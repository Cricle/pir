# pir-keymap

Engine-free keybinding policy for the pir coding agent.

It owns the one key-chord grammar, the binding definitions (ids, scopes,
platform defaults), layer resolution (`defaults → keybindings.json → settings →
plugin contributions`), conflict diagnostics and the immutable snapshot the TUI
dispatches against. It depends on no other workspace crate and has no terminal
dependency: the TUI converts its own key events into [`KeyChord`] values.

See `crates/pir-keymap/src/lib.rs` for the public surface.
