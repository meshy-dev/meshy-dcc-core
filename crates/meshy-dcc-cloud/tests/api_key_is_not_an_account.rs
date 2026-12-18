//! `MESHY_API_KEY` signs Hosted MCP calls but is never the local account that
//! redeems import tickets, and a caller preferring the Meshy sign-in uses the
//! key only without one. A test binary of its own, as it sets the variable.

use meshy_dcc_cloud::{
    AuthManager, CloudProfile, CredentialSource, ENV_MESHY_API_KEY, LocalAccount, Region,
    StoredCredentials, TokenStore,
};

const KEY: &str = "msy_0123456789abcdefghij";

fn signed_in(profile: &CloudProfile) -> StoredCredentials {
    let now = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .unwrap()
        .as_secs();
    StoredCredentials {
        region: profile.region,
        issuer: profile.oauth_issuer.clone(),
        mcp_resource: profile.mcp_resource.clone(),
        client_id: "meshy-dcc".to_string(),
        access_token: "access-of-the-sign-in".to_string(),
        refresh_token: Some("refresh-of-the-sign-in".to_string()),
        token_type: "Bearer".to_string(),
        scope: None,
        expires_at: now + 3600,
        generation: 1,
        updated_at: now,
        user_id: Some("user-1".to_string()),
        token_endpoint: None,
        sign_in_id: None,
        refresh_failed_at: None,
    }
}

#[tokio::test]
async fn an_api_key_is_not_the_local_account_and_yields_to_a_sign_in_when_asked() {
    let dir = tempfile::tempdir().unwrap();
    let store = TokenStore::new(dir.path());
    let profile = CloudProfile::from_env(Region::Global);
    let auth = || AuthManager::new(store.clone(), profile.clone()).unwrap();
    // SAFETY: the only test in this binary; nothing else reads the
    // environment while it is set.
    unsafe { std::env::set_var(ENV_MESHY_API_KEY, KEY) };

    let status = store.status(true).unwrap();
    assert!(status.signed_in, "the key is seen");
    assert_eq!(status.source, Some(CredentialSource::EnvApiKey));
    assert_eq!(store.local_account(), LocalAccount::SignedOut);
    // Without a sign-in, the key signs either way.
    let used = auth()
        .preferring_sign_in()
        .resolve_bearer_token()
        .await
        .unwrap();
    assert_eq!(used.source, CredentialSource::EnvApiKey);

    store.save(&signed_in(&profile)).unwrap();
    // The key still comes first by default...
    let used = auth().resolve_bearer_token().await.unwrap();
    assert_eq!(
        (used.source, used.bearer_token.as_str()),
        (CredentialSource::EnvApiKey, KEY)
    );
    // ...and the sign-in when preferred.
    let used = auth()
        .preferring_sign_in()
        .resolve_bearer_token()
        .await
        .unwrap();
    assert_eq!(
        (used.source, used.bearer_token.as_str()),
        (CredentialSource::OAuthStore, "access-of-the-sign-in")
    );
}
