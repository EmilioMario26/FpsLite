//! Shared memory between FpsLite.exe and FpsLiteHook.dll (inside the game).
//! FpsLite renders the overlay line into `pixels`; the hook draws it into the
//! game's back buffer just before Present.
use std::sync::atomic::{AtomicU32, AtomicU64};

pub const SHM_NAME: &str = "Local\\FpsLiteOverlay";
pub const MAGIC: u32 = 0x4C53_5046; // "FPSL"
pub const MAX_W: usize = 1280;
pub const MAX_H: usize = 96;

#[repr(C)]
pub struct Shm {
    pub magic: AtomicU32,
    /// Seqlock: odd while FpsLite is writing `w`, `h`, `pixels`.
    pub seq: AtomicU32,
    pub visible: AtomicU32,
    pub w: AtomicU32,
    pub h: AtomicU32,
    /// Distance from the top right corner of the back buffer, in pixels.
    pub margin_x: AtomicU32,
    pub margin_y: AtomicU32,
    /// Written by the hook every frame it draws.
    pub hooked_pid: AtomicU32,
    pub last_draw: AtomicU64,
    /// Premultiplied BGRA, row pitch `w`.
    pub pixels: [u32; MAX_W * MAX_H],
}
