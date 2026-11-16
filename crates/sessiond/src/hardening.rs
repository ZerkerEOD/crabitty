//! Start-up hardening (spec 4.3): refuse root, `PR_SET_DUMPABLE 0`, `RLIMIT_CORE 0`, `umask 077`, inherited descriptors closed, `SIGPIPE` ignored; directory checks (spec 18.1).
//!
//! Owner: WP-DAEMON (spec 26.3). WP-0 skeleton: empty.
