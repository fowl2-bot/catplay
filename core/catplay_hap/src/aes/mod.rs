mod cbc;
mod ctr;
#[cfg(target_os = "linux")]
mod ctr_kernel;
#[cfg(feature = "openssl")]
mod ctr_openssl;
mod ctr_prefetch;
mod ctr_soft;

pub use crate::prefetch::{PrefetchResult, PrefetchStats, PrefetchStatus};
pub use cbc::Aes128Cbc;
pub use ctr::Aes128Ctr;
#[cfg(target_os = "linux")]
pub use ctr_kernel::{Aes128CtrKernelStream, AfAlgError};
#[cfg(feature = "openssl")]
pub use ctr_openssl::Aes128CtrOpenSsl;
pub use ctr_prefetch::{Aes128CtrBackend, Aes128CtrBackendError, Aes128CtrEngine, Aes128CtrPrefetch, DEFAULT_PREFETCH_CAPACITY, PrefetchError};
pub use ctr_soft::Aes128CtrSoft;

