//! Hostile-server tests of the HTTPS transport and the registry client
//! (plugins spec 14.6), against servers started here on 127.0.0.1 with
//! ephemeral ports and a throwaway CA generated per run. The client trusts
//! that CA only through the test-only constructor; the platform-trust
//! transport must refuse it.

mod client;
mod transport;
