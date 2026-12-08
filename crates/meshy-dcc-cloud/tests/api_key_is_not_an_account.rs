//! `MESHY_API_KEY` signs Hosted MCP calls but is never the local account that
//! redeems import tickets. A test binary of its own, as it sets the variable.

use meshy_dcc_cloud::{CredentialSource, ENV_MESHY_API_KEY, LocalAccount, TokenStore};

#[test]
fn an_api_key_is_not_the_local_account() {
    let dir = tempfile::tempdir().unwrap();
    let store = TokenStore::new(dir.path());
    // SAFETY: the only test in this binary; nothing else reads the
    // environment while it is set.
    unsafe { std::env::set_var(ENV_MESHY_API_KEY, "msy_0123456789abcdefghij") };

    let status = store.status(true).unwrap();
    assert!(status.signed_in, "the key is seen");
    assert_eq!(status.source, Some(CredentialSource::EnvApiKey));
    assert_eq!(store.local_account(), LocalAccount::SignedOut);
}
