//! The payload decoders of the `vajradb-mqtt` connector: [`uns`] for plain Unified Namespace
//! topics with JSON payloads, [`sparkplug`] for Sparkplug B. Times are milliseconds since the
//! Unix epoch. The binary (`src/main.rs`) subscribes, batches and sends.

pub mod sparkplug;
pub mod uns;
