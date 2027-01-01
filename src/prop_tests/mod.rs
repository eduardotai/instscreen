//! Property-based regression test suite covering every bug ever fixed in instScreen.
//!
//! Each property test cites the commit hash(es) where the bug was fixed and asserts the
//! underlying behavioral/security invariant across randomized inputs using `proptest`.

mod content_security_ui;
mod crypto_net;
mod layout;
mod media_gpu;
