use hya_bus::{
    Packet, conversion, dispatch::provider::oauth_host, test_host::TestHost, wire::provider as p,
};
use serde_json::Value;

pub fn post(host: &TestHost, status: u32, body: Value, tokens: &[(&str, u64)]) {
    let mut packet = Packet::new(p::PostResponse {
        status,
        secret_tokens: tokens
            .iter()
            .map(|(name, token)| ((*name).into(), *token))
            .collect(),
        ..Default::default()
    });
    packet.message.public_body = Some(conversion::json(&mut packet, &body).unwrap());
    host.script(oauth_host::POST, Ok(packet)).unwrap();
}

pub fn receipt(host: &TestHost, account: Option<&str>) {
    host.script(
        oauth_host::SAVE_CREDENTIAL,
        Ok(Packet::new(p::OAuthCredentialReceipt {
            credential_handle: 98,
            expires_at_millis: Some(1893456000000),
            account_id: account.map(str::to_owned),
        })),
    )
    .unwrap();
}
