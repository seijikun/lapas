//! Network Block Device server.
//!
//! - [`NbdBlockDevice`]: implement to export a block device; [`FileDevice`] and [`CowDevice`] are provided.
//! - [`NbdExportRegistry`]: resolves export names to [`NbdExportHandle`]s, which describe an export
//!   and open it on demand.
//! - [`serve`]: runs the protocol (fixed newstyle negotiation, out-of-order transmission).

mod device;
mod protocol;
mod registry;

pub use device::*;
pub use protocol::serve;
pub use registry::*;
