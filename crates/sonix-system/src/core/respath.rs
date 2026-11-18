//! Port of `src/system/core/respath.h`: where the read-only resources live.
//! On the device the rootfs path; on the host the same tree relative to the
//! working directory (C: `HOST_BUILD`, here: anything that is not MIPS).

#[cfg(target_arch = "mips")]
pub const RESOURCE_DIR: &str = "/usr/resource";
#[cfg(target_arch = "mips")]
pub const SONIX_RESOURCE_DIR: &str = "/usr/resource/sonix";

#[cfg(not(target_arch = "mips"))]
pub const RESOURCE_DIR: &str = "usr/resource";
#[cfg(not(target_arch = "mips"))]
pub const SONIX_RESOURCE_DIR: &str = "usr/resource/sonix";
