// PlayOut's PS5 package helper (Rust port). GPL-3.0-or-later (see LICENSE).
//
//! The package engine: a port of the parts of ProsperoPkgTool (c) pearlxcore, MIT, that reading and unpacking a
//! finalized debug (fake) PS5 package goes through. See LICENSES-THIRD-PARTY.txt.

pub mod crypto;
pub mod inner_image_reader;
pub mod inner_mount_stream;
pub mod inner_pfs_reader;
pub mod kraken_decoder;
pub mod naps_dialect_registry;
mod naps_indexed_logical_map;
pub mod naps_layout;
mod naps_sparse_fidx_dialect;
pub mod outer_pfs_reader;
pub mod package_content;
pub mod package_reader;
