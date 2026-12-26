//! OS abstraction layer for the small, genuinely platform-specific pieces (clock, directories).
//! The big media modules (`capture`, `encoder`, `playback`, ...) are selected in `main.rs`: the
//! Windows implementation lives next to them in `src/`, the Linux twin in `src/platform/linux/`,
//! and the portable parts both share live in `src/media/`.

pub mod clock;
pub mod paths;
