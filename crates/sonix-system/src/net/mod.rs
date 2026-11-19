//! `src/system/net`: http (+ tls over the device's OpenSSL, opened at run
//! time) and wifi. hls, mdns, webcgi and wifitransfer follow with their users.

pub mod http;
#[cfg(unix)]
pub mod tls;
pub mod wifi;

/// Hands the network to the modules that took it through a trait.
pub fn register_hooks() {
    crate::device::ota::set_net(Some(std::sync::Arc::new(wifi::OtaNet)));
    crate::device::clock::set_http_get(Some(|url| {
        http::get(url, 16 * 1024, 5).map(|b| String::from_utf8_lossy(&b).into_owned())
    }));
}
