//! Types and traits to enable interoperability between the other Blitz crates without
//! circular or unnecessary dependencies.

pub mod clock;
pub mod devtools;
mod dom_string;
pub use dom_string::DomString;
pub mod events;
pub mod navigation;
pub mod net;
pub mod node_id;
pub mod shell;

pub use node_id::NodeId;
pub use smol_str::SmolStr;
