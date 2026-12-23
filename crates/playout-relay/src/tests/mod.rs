//! The relay's tests: upstream/metadata-relay/test, one file each, against in-memory stand-ins (fakes.rs) for
//! Workers KV, the Durable Object namespace and GitHub's REST API. No network access.

mod fakes;

mod appauth_tests;
mod contribute_tests;
mod database_format_tests;
mod database_tests;
mod dedupe_tests;
mod index_tests;
mod platforms_tests;
mod recomps_tests;
mod safety_tests;
mod validate_tests;
