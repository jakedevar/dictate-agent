//! `dictate copy N` asks for one entry by the number that the history shows.

use dictate_history::{HistoryConfig, HistoryStore, Interaction};
use dictate_proto::HistoryQuery;

#[test]
fn id_filter_returns_that_entry_or_none() {
    let store = HistoryStore::new(&HistoryConfig {
        db_path: ":memory:".into(),
        ..HistoryConfig::default()
    })
    .unwrap();
    for text in ["hello there", "hello again"] {
        store.commit(&Interaction {
            corrected_transcription: Some(text.into()),
            ..store.begin()
        });
    }
    let by_id = |id| {
        let query = HistoryQuery {
            id,
            ..HistoryQuery::default()
        };
        store.query(&query).unwrap().items
    };
    let all = by_id(None);
    assert_eq!(all.len(), 2);
    assert_eq!(by_id(Some(all[1].id)), all[1..]);
    assert!(by_id(Some(9999)).is_empty());
}
