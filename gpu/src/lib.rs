//! RIV GPU: frame scheduling and an optional D3D11/NVENC backend for RIV Hybrid.
//! The D3D11 module is available on Windows x64 only.
mod latest;
#[cfg(any(test, all(windows, target_arch = "x86_64")))]
mod regions;
pub use latest::{latest, Capture, Consumer};

#[cfg(all(windows, target_arch = "x86_64"))]
pub mod d3d11;
