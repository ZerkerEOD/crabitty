//! The `push` channel kind (supporter-services spec 10.3): seals each
//! delivery with `K_push` for every paired device with an enabled push
//! target and sends it through the relay. It implements
//! `crate::msg::PushPort`.
//!
//! Owner: WP-SERVICES (wave 3); empty in the WP-0 skeleton.
