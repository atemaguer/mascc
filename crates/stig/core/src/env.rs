//! The environment variables mascc reads: a hook caller's identity variables over this process's own.

/// The value of `name`: a hook caller's for an identity variable on a server thread ([`with_identity`]), else this
/// process's.
pub fn env_var(name: &str) -> Option<String> {
    if IDENTITY_VARS.contains(&name) {
        if let Some(v) = OVERLAY.with(|o| o.borrow().as_ref().and_then(|list| list.iter().find(|(k, _)| k == name).map(|(_, v)| v.clone()))) {
            return v;
        }
    }
    std::env::var(name).ok()
}

/// The variables a hook's caller names itself, which `mascc serve` takes from a `Hook` request instead of its own
/// environment (spec/grpc.md "What the hook does with a server"): one server runs the hooks of several agents, users
/// and workspaces. They are not part of the hook's environment digest.
pub const IDENTITY_VARS: &[&str] = &["MASCC_AGENT", "MASCC_OWNER", "MASCC_TASK", "MASCC_WORKSPACE", "MASCC_SYNC", "MASCC_HARNESS"];

/// A hook caller's identity variables: each name with its value, or None (unset).
type Identity = Vec<(String, Option<String>)>;

thread_local! {
    /// The identity variables of the hook event this thread runs for a server's caller (None: this process's own).
    static OVERLAY: std::cell::RefCell<Option<Identity>> = const { std::cell::RefCell::new(None) };
}

/// Run `f` with the identity variables ([`IDENTITY_VARS`]) of a hook's caller: each is the caller's value, or unset
/// when the caller did not set it, whatever this process's environment has. Other variables are this process's.
pub fn with_identity<T>(vars: &[(String, String)], f: impl FnOnce() -> T) -> T {
    let overlay: Identity =
        IDENTITY_VARS.iter().map(|k| (k.to_string(), vars.iter().find(|(n, _)| n == k).map(|(_, v)| v.clone()))).collect();
    OVERLAY.with(|o| *o.borrow_mut() = Some(overlay));
    struct Reset;
    impl Drop for Reset {
        fn drop(&mut self) {
            OVERLAY.with(|o| *o.borrow_mut() = None);
        }
    }
    let _reset = Reset;
    f()
}

/// An identity variable's value: the hook caller's on a server thread running its event ([`with_identity`]), else
/// this process's ([`env_var`] consults the caller's first for these names).
pub fn identity_var(name: &str) -> Option<String> {
    env_var(name)
}

/// This process's values of the identity variables that are set.
pub fn identity_of_process() -> Vec<(String, String)> {
    IDENTITY_VARS.iter().filter_map(|k| std::env::var(k).ok().map(|v| (k.to_string(), v))).collect()
}

#[cfg(test)]
mod identity_tests {
    use super::*;

    #[test]
    fn a_callers_identity_replaces_this_processs_on_its_thread_only() {
        let r = with_identity(&[("MASCC_AGENT".into(), "bob".into())], || (identity_var("MASCC_AGENT"), identity_var("MASCC_OWNER")));
        assert_eq!(r, (Some("bob".into()), None));
        assert_eq!(identity_var("MASCC_AGENT"), std::env::var("MASCC_AGENT").ok(), "back to the process's");
    }
}
