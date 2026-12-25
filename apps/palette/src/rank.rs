//! How well a thing matches what was typed: the file index's ranking
//! ([`olo_file_index::rank`]), which the Armada daemon's Find ranks file
//! names by too.

pub use olo_file_index::rank::{score, score_in, words};
