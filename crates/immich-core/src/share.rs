//! Parsing of Immich share links.
//!
//! Immich produces two styles of public link:
//!   https://photos.example.com/share/<KEY>   -> API auth via `?key=<KEY>`
//!   https://photos.example.com/s/<SLUG>      -> API auth via `?slug=<SLUG>` (custom URL)
//!
//! Albums chosen after signing in are stored as the album's own web address,
//!   https://photos.example.com/albums/<ID>   -> API auth via the account's API key

use crate::Error;
use url::Url;

#[derive(Clone, Debug, PartialEq, Eq)]
pub enum ShareAuth {
    Key(String),
    Slug(String),
    /// An album of a signed-in account (needs that account's API key).
    Album(String),
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct ShareLink {
    /// Server origin, e.g. `https://photos.example.com` (no trailing slash).
    pub server: String,
    pub auth: ShareAuth,
}

impl ShareLink {
    pub fn parse(input: &str) -> Result<Self, Error> {
        let input = input.trim();
        let url = Url::parse(input).map_err(|_| Error::InvalidShareLink("not a valid URL".into()))?;
        if url.scheme() != "https" && url.scheme() != "http" {
            return Err(Error::InvalidShareLink("link must start with https://".into()));
        }
        let host = url
            .host_str()
            .ok_or_else(|| Error::InvalidShareLink("link has no host".into()))?;
        let server = match url.port() {
            Some(p) => format!("{}://{}:{}", url.scheme(), host, p),
            None => format!("{}://{}", url.scheme(), host),
        };

        let segs: Vec<&str> = url
            .path_segments()
            .map(|s| s.filter(|p| !p.is_empty()).collect())
            .unwrap_or_default();

        // Allow either /share/<key> or /s/<slug>, possibly followed by more path
        // (e.g. /share/<key>/photos/<id> when copied from an opened photo).
        let auth = match segs.as_slice() {
            ["share", key, ..] => ShareAuth::Key((*key).to_string()),
            ["s", slug, ..] => ShareAuth::Slug((*slug).to_string()),
            ["albums", id, ..] => ShareAuth::Album((*id).to_string()),
            _ => {
                return Err(Error::InvalidShareLink(
                    "expected a link like https://your-server/share/XXXX".into(),
                ))
            }
        };
        Ok(Self { server, auth })
    }

    /// The same album link on another address, e.g. the home-network or
    /// Tailscale address of the same Immich server (only the server changes;
    /// `/s/...` or `/share/...` stays the same).
    pub fn with_server(&self, server: &str) -> ShareLink {
        ShareLink { server: server.trim_end_matches('/').to_string(), auth: self.auth.clone() }
    }

    /// Query parameter used to authenticate API calls with this link
    /// (none for account albums, which use an API key header instead).
    pub fn auth_param(&self) -> Option<(&'static str, &str)> {
        match &self.auth {
            ShareAuth::Key(k) => Some(("key", k.as_str())),
            ShareAuth::Slug(s) => Some(("slug", s.as_str())),
            ShareAuth::Album(_) => None,
        }
    }

    /// An album of a signed-in account (rather than a share link).
    pub fn is_account_album(&self) -> bool {
        matches!(self.auth, ShareAuth::Album(_))
    }

    /// The web address of an account album, as stored in the album list.
    pub fn account_album_url(server: &str, album_id: &str) -> String {
        format!("{}/albums/{album_id}", server.trim_end_matches('/'))
    }
}

/// Normalise a server address such as `https://192.168.1.123:2283` to
/// `scheme://host[:port]`. Anything after the address is ignored, so pasting
/// a whole album link works too. Without a scheme, `http://` is assumed for
/// home-network addresses (like a bare IP) and `https://` otherwise.
pub fn parse_server(input: &str) -> Result<String, Error> {
    let (scheme, host, port) = split_server(input)?;
    Ok(match port {
        Some(p) => format!("{scheme}://{host}:{p}"),
        None => format!("{scheme}://{host}"),
    })
}

/// Immich's own port (what a LAN address answers on without a reverse proxy).
pub const IMMICH_PORT: u16 = 2283;

/// The addresses worth trying for what someone typed as a server address.
/// Without a port, Immich's own port 2283 is tried too, so a bare LAN IP
/// like `192.168.1.135` works without knowing about ports.
pub fn server_candidates(input: &str) -> Result<Vec<String>, Error> {
    let first = parse_server(input)?;
    let (scheme, host, port) = split_server(input)?;
    let mut out = vec![first];
    if port.is_none() {
        out.push(format!("{scheme}://{host}:{IMMICH_PORT}"));
    }
    Ok(out)
}

/// Scheme, host and explicit port. With no scheme typed, a home-network
/// address (IP, `localhost`, `*.local`, `*.lan`, a single word) gets http,
/// since Immich on a LAN usually has no certificate; anything else https.
fn split_server(input: &str) -> Result<(String, String, Option<u16>), Error> {
    let input = input.trim();
    let with_scheme = if input.contains("://") {
        input.to_string()
    } else {
        let host_part = input.split(['/', '?', '#']).next().unwrap_or("");
        let probe = Url::parse(&format!("http://{host_part}")).ok();
        let local = probe.as_ref().and_then(|u| u.host()).is_some_and(|h| is_local_host(&h));
        format!("{}://{input}", if local { "http" } else { "https" })
    };
    let url = Url::parse(&with_scheme).map_err(|_| Error::InvalidShareLink("not a valid address".into()))?;
    if url.scheme() != "https" && url.scheme() != "http" {
        return Err(Error::InvalidShareLink("address must start with https:// or http://".into()));
    }
    let host = url.host_str().ok_or_else(|| Error::InvalidShareLink("address has no host".into()))?;
    Ok((url.scheme().to_string(), host.to_string(), url.port()))
}

fn is_local_host(h: &url::Host<&str>) -> bool {
    match h {
        url::Host::Ipv4(_) | url::Host::Ipv6(_) => true,
        url::Host::Domain(d) => {
            let d = d.to_ascii_lowercase();
            !d.contains('.') || d.ends_with(".local") || d.ends_with(".lan") || d.ends_with(".home.arpa")
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parses_account_album_links() {
        let l = ShareLink::parse("https://photos.example.com/albums/0b5c-11/").unwrap();
        assert_eq!(l.auth, ShareAuth::Album("0b5c-11".into()));
        assert!(l.is_account_album());
        assert_eq!(l.auth_param(), None);
        assert_eq!(ShareLink::account_album_url("https://photos.example.com/", "0b5c-11"), "https://photos.example.com/albums/0b5c-11");
    }

    #[test]
    fn server_addresses() {
        assert_eq!(parse_server("192.168.1.135").unwrap(), "http://192.168.1.135");
        assert_eq!(parse_server("nas.local:2283").unwrap(), "http://nas.local:2283");
        assert_eq!(parse_server("photos.example.com").unwrap(), "https://photos.example.com");
        assert_eq!(parse_server("https://192.168.1.135/").unwrap(), "https://192.168.1.135");
        assert_eq!(
            server_candidates("192.168.1.135").unwrap(),
            ["http://192.168.1.135", "http://192.168.1.135:2283"]
        );
        assert_eq!(
            server_candidates("http://192.168.1.135").unwrap(),
            ["http://192.168.1.135", "http://192.168.1.135:2283"]
        );
        assert_eq!(server_candidates("http://192.168.1.135:2283").unwrap(), ["http://192.168.1.135:2283"]);
        assert!(server_candidates("ftp://x").is_err());
    }

    #[test]
    fn parses_key_links() {
        let l = ShareLink::parse("https://photos.example.com/share/AbC-123_xyz").unwrap();
        assert_eq!(l.server, "https://photos.example.com");
        assert_eq!(l.auth, ShareAuth::Key("AbC-123_xyz".into()));
        assert_eq!(l.auth_param(), Some(("key", "AbC-123_xyz")));
    }

    #[test]
    fn parses_slug_links_with_port_and_trailing_path() {
        let l = ShareLink::parse("  http://10.0.0.5:2283/s/family/photos/abc  ").unwrap();
        assert_eq!(l.server, "http://10.0.0.5:2283");
        assert_eq!(l.auth, ShareAuth::Slug("family".into()));
    }

    #[test]
    fn swaps_only_the_server() {
        let l = ShareLink::parse("https://immich.theacetwo.net/s/thealbumiwannashare").unwrap();
        let home = l.with_server("https://192.168.1.123:2283");
        assert_eq!(home.server, "https://192.168.1.123:2283");
        assert_eq!(home.auth, ShareAuth::Slug("thealbumiwannashare".into()));
    }

    #[test]
    fn parses_server_addresses() {
        assert_eq!(parse_server("https://192.168.1.123:2283").unwrap(), "https://192.168.1.123:2283");
        assert_eq!(parse_server(" http://100.64.0.5:2283/s/album ").unwrap(), "http://100.64.0.5:2283");
        assert_eq!(parse_server("192.168.1.123:2283").unwrap(), "http://192.168.1.123:2283");
        assert!(parse_server("ftp://x").is_err());
    }

    #[test]
    fn rejects_non_share_links() {
        assert!(ShareLink::parse("https://photos.example.com/photos/123").is_err());
        assert!(ShareLink::parse("photos.example.com/share/abc").is_err());
        assert!(ShareLink::parse("ftp://x/share/abc").is_err());
    }
}
