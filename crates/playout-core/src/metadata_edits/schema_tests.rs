//! Port of `src/main/metadata-edits/schema.test.ts`.

use playout_shared::metadata_edit::MetadataEdit;
use serde_json::{json, Value};

use super::schema::{for_cloud, safe_parse_metadata_edit};

/// A value as JSON, for the TS `toEqual` on plain objects.
fn j(edit: &MetadataEdit) -> Value {
    serde_json::to_value(edit).expect("serializable")
}

mod review_score_sources {
    use super::*;

    #[test]
    fn accepts_game_mag_ratings_source_locally_and_leaves_it_out_of_what_the_cloud_gets() {
        let edit =
            safe_parse_metadata_edit(&json!({ "reviewScore": { "score": 96, "source": "gmr" } }))
                .expect("a valid edit");
        assert_eq!(
            j(&edit),
            json!({ "reviewScore": { "score": 96, "source": "gmr" } })
        );
        assert_eq!(
            j(&for_cloud(&edit)),
            json!({ "reviewScore": { "score": 96 } })
        );
        let source_only: MetadataEdit = serde_json::from_value(
            json!({ "reviewScore": { "source": "gmr" }, "genres": ["RPG"] }),
        )
        .expect("an edit");
        assert_eq!(j(&for_cloud(&source_only)), json!({ "genres": ["RPG"] }));
        let steam: MetadataEdit =
            serde_json::from_value(json!({ "reviewScore": { "score": 90, "source": "steam" } }))
                .expect("an edit");
        // `toBe(steam)`: the edit comes back as it is.
        assert_eq!(for_cloud(&steam), steam);
    }
}
