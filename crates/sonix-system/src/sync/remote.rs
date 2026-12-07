//! The content view's calls (protocol.md, "Providers and what to sync"):
//! the providers of the device's owner, their playlists with the checkbox,
//! "search new media" and the virtual list of single items. Every change
//! goes to the proxy first; the device syncs afterwards to mirror it.

use super::model::quote;
use super::transport::{NetError, Reply, Transport};
use crate::core::json::{Doc, TokId, Type};

#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct Provider {
    pub id: String,
    /// "navidrome", "audiobookshelf", ...
    pub kind: String,
    pub name: String,
    pub media_kinds: Vec<String>,
    /// Shown, not usable until its owner signed in since the proxy started.
    pub locked: bool,
    pub last_error: Option<String>,
    pub selected_playlists: i64,
    pub virtual_items: i64,
}

#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct ProviderPlaylist {
    pub id: String,
    pub smart: bool,
    pub name: String,
    pub item_count: Option<i64>,
    pub selected: bool,
}

/// An item or a collection (album, series, podcast) of a search, or an
/// entry of the virtual list.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct Hit {
    pub id: String,
    /// "track", "audiobook", "album", ...
    pub kind: String,
    pub title: String,
    /// Artist / author / album, whatever says what it is.
    pub subtitle: String,
    pub in_virtual: bool,
    pub collection: bool,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum ApiError {
    /// 401: the token was revoked.
    Unauthorized,
    /// 409: the provider is locked until its owner signs in.
    Locked,
    /// 404: no such provider / playlist / item (any more).
    NotFound,
    Network,
    Server(i32),
    Protocol,
}

fn check(r: Result<Reply, NetError>) -> Result<Reply, ApiError> {
    let r = r.map_err(|_| ApiError::Network)?;
    match r.status {
        s if (200..300).contains(&s) => Ok(r),
        401 => Err(ApiError::Unauthorized),
        404 => Err(ApiError::NotFound),
        409 => Err(ApiError::Locked),
        s => Err(ApiError::Server(s)),
    }
}

/// A path segment or query value, percent-encoded.
pub fn escape(s: &str) -> String {
    let mut out = String::with_capacity(s.len());
    for b in s.bytes() {
        if b.is_ascii_alphanumeric() || b"-._~".contains(&b) {
            out.push(b as char);
        } else {
            out.push_str(&format!("%{b:02X}"));
        }
    }
    out
}

fn s(d: &Doc, o: TokId, k: &str) -> String {
    d.obj_str(o, k).unwrap_or_default()
}

fn list<T>(text: &str, key: &str, f: impl Fn(&Doc, TokId) -> Option<T>) -> Result<Vec<T>, ApiError> {
    let d = Doc::parse(text).ok_or(ApiError::Protocol)?;
    let a = d.get(d.root(), key).filter(|&a| d.ty(a) == Some(Type::Array)).ok_or(ApiError::Protocol)?;
    Ok(d.items(a).filter_map(|t| f(&d, t)).collect())
}

pub fn parse_providers(text: &str) -> Result<Vec<Provider>, ApiError> {
    list(text, "providers", |d, t| {
        Some(Provider {
            id: d.obj_str(t, "id").filter(|i| !i.is_empty())?,
            kind: s(d, t, "type"),
            name: s(d, t, "name"),
            media_kinds: d.get(t, "media_kinds").map(|a| d.items(a).filter_map(|k| d.str(k)).collect()).unwrap_or_default(),
            locked: d.obj_bool(t, "locked", false),
            last_error: d.obj_str(t, "last_error").filter(|e| !e.is_empty()),
            selected_playlists: d.obj_int(t, "selected_playlists", 0),
            virtual_items: d.obj_int(t, "virtual_items", 0),
        })
    })
}

pub fn parse_playlists(text: &str) -> Result<Vec<ProviderPlaylist>, ApiError> {
    list(text, "playlists", |d, t| {
        Some(ProviderPlaylist {
            id: d.obj_str(t, "id").filter(|i| !i.is_empty())?,
            smart: d.obj_str(t, "kind").as_deref() == Some("smart"),
            name: s(d, t, "name"),
            item_count: d.get(t, "item_count").filter(|&n| d.ty(n) == Some(Type::Number)).and_then(|n| d.int(n)),
            selected: d.obj_bool(t, "selected", false),
        })
    })
}

fn hit(d: &Doc, t: TokId, collection: bool) -> Option<Hit> {
    let opt = |k: &str| d.obj_str(t, k).filter(|v| !v.is_empty());
    let subtitle = if collection {
        opt("subtitle")
    } else {
        match (opt("artist").or_else(|| opt("author")), opt("album")) {
            (Some(a), Some(b)) => Some(format!("{a} · {b}")),
            (a, b) => a.or(b),
        }
    };
    Some(Hit {
        id: opt("id")?,
        kind: s(d, t, "kind"),
        title: s(d, t, "title"),
        subtitle: subtitle.unwrap_or_default(),
        in_virtual: d.obj_bool(t, "in_virtual", false),
        collection,
    })
}

/// `GET …/search`: the items first, then albums, series, podcasts.
pub fn parse_hits(text: &str) -> Result<Vec<Hit>, ApiError> {
    let mut out = list(text, "items", |d, t| hit(d, t, false))?;
    if let Some(d) = Doc::parse(text) {
        if let Some(a) = d.get(d.root(), "collections").filter(|&a| d.ty(a) == Some(Type::Array)) {
            out.extend(d.items(a).filter_map(|t| hit(&d, t, true)));
        }
    }
    Ok(out)
}

pub fn providers(tr: &dyn Transport) -> Result<Vec<Provider>, ApiError> {
    parse_providers(&check(tr.get("/v1/providers", ""))?.body)
}

pub fn playlists(tr: &dyn Transport, provider: &str) -> Result<Vec<ProviderPlaylist>, ApiError> {
    parse_playlists(&check(tr.get(&format!("/v1/providers/{}/playlists", escape(provider)), ""))?.body)
}

/// The checkbox: the state the proxy now has.
pub fn set_selected(tr: &dyn Transport, provider: &str, playlist: &str, on: bool) -> Result<bool, ApiError> {
    let r = check(tr.send("PUT", &format!("/v1/providers/{}/playlists/{}", escape(provider), escape(playlist)), Some(&format!("{{\"selected\":{on}}}"))))?;
    let d = Doc::parse(&r.body);
    Ok(d.as_ref().map_or(on, |d| d.obj_bool(d.root(), "selected", on)))
}

pub fn search(tr: &dyn Transport, provider: &str, query: &str, limit: u32) -> Result<Vec<Hit>, ApiError> {
    parse_hits(&check(tr.get(&format!("/v1/providers/{}/search?q={}&limit={limit}", escape(provider), escape(query.trim())), ""))?.body)
}

pub fn virtual_items(tr: &dyn Transport, provider: &str) -> Result<Vec<Hit>, ApiError> {
    let mut v = parse_hits(&check(tr.get(&format!("/v1/providers/{}/virtual", escape(provider)), ""))?.body)?;
    for h in &mut v {
        h.in_virtual = true;
    }
    Ok(v)
}

/// Adds (PUT) or removes (DELETE) one entry of the virtual list. Removing
/// what is not in it (404) is what was asked for.
pub fn set_virtual(tr: &dyn Transport, provider: &str, item: &str, add: bool) -> Result<(), ApiError> {
    let path = format!("/v1/providers/{}/virtual/{}", escape(provider), escape(item));
    match check(tr.send(if add { "PUT" } else { "DELETE" }, &path, None)) {
        Ok(_) => Ok(()),
        Err(ApiError::NotFound) if !add => Ok(()),
        Err(e) => Err(e),
    }
}

/// The body of `POST /v1/sync`.
pub fn sync_body(provider: Option<&str>) -> String {
    provider.map_or_else(|| "{}".to_string(), |p| format!("{{\"provider_id\":{}}}", quote(p)))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parse_the_content_view() {
        let p = parse_providers(
            r#"{"providers":[{"id":"p3fa91c02","type":"navidrome","name":"Home music","media_kinds":["music"],"locked":false,"last_error":null,"selected_playlists":3,"virtual_items":12},
            {"id":"pab","type":"audiobookshelf","name":"Books","media_kinds":["audiobook","podcast"],"locked":true,"future":1},{"name":"no id"}]}"#,
        )
        .unwrap();
        assert_eq!(p.len(), 2);
        assert_eq!((p[0].selected_playlists, p[0].virtual_items, p[0].locked), (3, 12, false));
        assert_eq!(p[1].media_kinds, vec!["audiobook", "podcast"]);
        assert!(p[1].locked);
        let l = parse_playlists(r#"{"playlists":[{"id":"col_1","kind":"playlist","name":"Road trip","item_count":40,"selected":true},{"id":"spl_1","kind":"smart","name":"Fresh","item_count":null,"selected":false}]}"#).unwrap();
        assert_eq!((l[0].item_count, l[0].selected, l[1].smart, l[1].item_count), (Some(40), true, true, None));
        let h = parse_hits(
            r#"{"items":[{"id":"itm_1","kind":"track","title":"Song","artist":"A","album":"B","in_virtual":true}],"collections":[{"id":"col_9","kind":"album","title":"B","subtitle":"A","in_virtual":false}]}"#,
        )
        .unwrap();
        assert_eq!(h.len(), 2);
        assert_eq!((h[0].subtitle.as_str(), h[0].in_virtual, h[1].collection), ("A · B", true, true));
        assert_eq!(parse_providers("{}"), Err(ApiError::Protocol));
        assert_eq!(escape("a b/ü?&"), "a%20b%2F%C3%BC%3F%26");
        assert_eq!(sync_body(Some("p\"1")), r#"{"provider_id":"p\"1"}"#);
        assert_eq!(sync_body(None), "{}");
    }
}
