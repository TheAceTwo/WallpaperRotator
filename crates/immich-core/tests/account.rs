//! Signing in and using account albums, against a mock Immich server.

use immich_core::{list_albums, Error, ImmichClient, ShareLink, SignIn};
use serde_json::json;
use wiremock::matchers::{body_partial_json, header, method, path, query_param};
use wiremock::{Mock, MockServer, Request, ResponseTemplate};

#[tokio::test]
async fn signs_in_makes_a_key_and_signs_the_session_out() {
    let s = MockServer::start().await;
    Mock::given(method("POST")).and(path("/api/oauth/authorize"))
        .and(body_partial_json(json!({ "redirectUri": "app.immich:///oauth-callback" })))
        .respond_with(|req: &Request| {
            let body: serde_json::Value = req.body_json().unwrap();
            assert!(body["codeChallenge"].as_str().unwrap().len() >= 43);
            let state = body["state"].as_str().unwrap();
            ResponseTemplate::new(201).set_body_json(json!({ "url": format!("https://accounts.google.com/o?state={state}") }))
        })
        .mount(&s).await;
    Mock::given(method("POST")).and(path("/api/oauth/callback"))
        .respond_with(ResponseTemplate::new(201).set_body_json(json!({
            "accessToken": "tok", "userId": "u1", "userEmail": "cody@example.com"
        })))
        .mount(&s).await;
    Mock::given(method("POST")).and(path("/api/api-keys")).and(header("authorization", "Bearer tok"))
        .and(body_partial_json(json!({ "name": "Cody’s Wallpapers on PC" })))
        .respond_with(ResponseTemplate::new(201).set_body_json(json!({ "secret": "KEY" })))
        .mount(&s).await;
    Mock::given(method("POST")).and(path("/api/auth/logout")).and(header("authorization", "Bearer tok"))
        .respond_with(ResponseTemplate::new(200)).expect(1).mount(&s).await;

    let sign_in = SignIn::start(&s.uri()).await.unwrap();
    let state = url::Url::parse(&sign_in.url).unwrap().query_pairs().find(|(k, _)| k == "state").unwrap().1.into_owned();
    let back = format!("app.immich:///oauth-callback?code=c&state={state}");
    assert!(sign_in.is_callback(&back));
    let account = sign_in.finish(&back, "Cody’s Wallpapers on PC").await.unwrap();
    assert_eq!((account.api_key.as_str(), account.email.as_str(), account.user_id.as_str()), ("KEY", "cody@example.com", "u1"));
}

#[tokio::test]
async fn lists_own_and_shared_albums_once() {
    let s = MockServer::start().await;
    let own = json!({ "id": "a1", "albumName": "Trips", "assetCount": 5, "ownerId": "u1", "owner": { "name": "Cody" } });
    let theirs = json!({ "id": "a2", "albumName": "family", "assetCount": 9, "ownerId": "u2", "owner": { "name": "Mom" } });
    Mock::given(path("/api/albums")).and(query_param("shared", "true")).and(header("x-api-key", "K"))
        .respond_with(ResponseTemplate::new(200).set_body_json(json!([own.clone(), theirs])))
        .mount(&s).await;
    Mock::given(path("/api/albums")).and(header("x-api-key", "K"))
        .respond_with(ResponseTemplate::new(200).set_body_json(json!([own])))
        .mount(&s).await;

    let albums = list_albums(&s.uri(), "K", "u1").await.unwrap();
    let names: Vec<_> = albums.iter().map(|a| (a.name.as_str(), a.owner.as_deref())).collect();
    assert_eq!(names, [("family", Some("Mom")), ("Trips", None)]);
}

#[tokio::test]
async fn account_album_uses_the_api_key() {
    let s = MockServer::start().await;
    Mock::given(path("/api/albums/a1")).and(header("x-api-key", "K"))
        .respond_with(ResponseTemplate::new(200).set_body_json(json!({
            "id": "a1", "albumName": "Trips",
            "assets": [{ "id": "p", "type": "IMAGE", "originalMimeType": "image/jpeg" }]
        })))
        .mount(&s).await;
    let link = ShareLink::parse(&ShareLink::account_album_url(&s.uri(), "a1")).unwrap();
    let c = ImmichClient::new(link.clone()).unwrap().with_api_key(Some("K".into()));
    assert_eq!(c.list_assets().await.unwrap().len(), 1);
    assert_eq!(c.album_name().await.unwrap().as_deref(), Some("Trips"));

    Mock::given(path("/api/albums/a1")).and(header("x-api-key", "old"))
        .respond_with(ResponseTemplate::new(401)).mount(&s).await;
    let revoked = ImmichClient::new(link).unwrap().with_api_key(Some("old".into()));
    assert!(matches!(revoked.list_assets().await, Err(Error::SignedOut)));
}
