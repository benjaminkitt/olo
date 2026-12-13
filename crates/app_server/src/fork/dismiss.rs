//! A workspace change on a display closes the palette's overlays there
//! (the owner, 2026-12-12: "If the palette is in focus, then I swipe to
//! switch to a workspace that has Artemis fullscreen, the keyboard is
//! still completely captured by the palette. I can hit Esc and it
//! resolves, but it would be ideal if the palette automatically is
//! dismissed if it is no longer visible."). The palette, its Keyboard
//! Shortcuts sheet and a window's menu sit on an overlay that takes every
//! key; on another workspace they are about what is gone, and under a
//! fullscreen window nothing shows them.
//!
//! Fork only (FORK.md). It hooks into desktop.rs `switch_workspace_on`
//! with one statement after `overview_interrupted`.

use smithay::{desktop::layer_map_for_output, output::Output};

/// The overlays the palette opens (their layer namespaces).
const PALETTE: [&str; 3] = ["palette", "shortcuts", "window-menu"];

/// Whether a layer surface named `namespace` closes when its display
/// changes workspace.
pub fn closes(namespace: &str) -> bool {
    PALETTE.contains(&namespace)
}

/// Ask the palette's overlays on `output` to close (they close as the
/// palette's Esc closes them).
pub fn workspace_changing(output: &Output) {
    for l in layer_map_for_output(output).layers().filter(|l| closes(l.namespace())) {
        tracing::info!(namespace = l.namespace(), "fork: closing the palette for a workspace change");
        l.layer_surface().send_close();
    }
}

#[cfg(test)]
#[path = "dismiss_tests.rs"]
mod tests;
