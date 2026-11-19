//! `src/system/net`: http (+ tls over the device's OpenSSL, opened at run
//! time), wifi, hls, the mDNS responder and the Wi-Fi transfer server (with
//! the player's own listing CGI).

pub mod hls;
pub mod http;
pub mod mdns;
#[cfg(unix)]
pub mod tls;
pub mod webcgi;
pub mod wifi;
pub mod wifitransfer;

/// Hands the network to the modules that took it through a trait.
pub fn register_hooks() {
    crate::device::ota::set_net(Some(std::sync::Arc::new(wifi::OtaNet)));
    crate::device::clock::set_http_get(Some(|url| {
        http::get(url, 16 * 1024, 5).map(|b| String::from_utf8_lossy(&b).into_owned())
    }));
}
