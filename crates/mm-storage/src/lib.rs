//! Storage. Disk never sits on the quoting path: writers run on their own thread and are fed
//! through bounded channels (brief §2.1).

pub mod journal;
pub mod tick;
