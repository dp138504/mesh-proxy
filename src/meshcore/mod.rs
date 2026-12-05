//! Bridge between the radio scheduler and a MeshCore host (openhop_repeater)
//! speaking the MeshCore KISS modem protocol over a pty.

pub mod kiss;
pub mod modem;
pub mod pty;
