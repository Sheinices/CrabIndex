use chrono::{Duration, TimeZone, Utc};
use crab_core::config::{self, AppOptions};
use crab_core::fdb;
use crab_core::models::TorrentDetails;
use crab_core::time;

const H1: &str = "1111111111111111111111111111111111111111";
const H2: &str = "2222222222222222222222222222222222222222";

fn row(tracker: &str, url: &str, hash: &str) -> TorrentDetails {
    let mut t = TorrentDetails::new(tracker, &["serial"], url, "First Seen Show");
    t.name = "First Seen Show".into();
    t.originalname = "First Seen Show".into();
    t.magnet = format!("magnet:?xt=urn:btih:{hash}");
    // the topic date, which the tracker never moves
    t.createTime = Utc.with_ymd_and_hms(2026, 1, 1, 0, 0, 0).unwrap();
    t
}

fn stored(key: &str, url: &str) -> TorrentDetails {
    fdb::open_read(key, false, false)[url].clone()
}

#[test]
fn an_infohash_keeps_one_first_seen_time_everywhere() {
    let original = std::env::current_dir().unwrap();
    let dir = std::env::temp_dir().join(format!("crab-first-seen-{}", uuid::Uuid::new_v4()));
    std::fs::create_dir_all(&dir).unwrap();
    std::env::set_current_dir(&dir).unwrap();
    let mut options = AppOptions::default();
    options.logFdb = false;
    config::set_current(options);

    let key = fdb::key_for_torrent("First Seen Show", "First Seen Show");
    let (a, b) = ("https://a.test/topic/1", "https://b.test/topic/9");
    let topic_date = row("rutor", a, H1).createTime;

    // a new topic: the tracker's date is the best answer there is
    fdb::add_or_update(&[row("rutor", a, H1)]);
    assert_eq!(stored(&key, a).firstSeen, topic_date);

    // same hash, other display name / trackers: not a new torrent
    let mut renamed = row("rutor", a, H1);
    renamed.magnet.push_str("&dn=episode-2&tr=udp://t.test:1");
    fdb::add_or_update(&[renamed]);
    assert_eq!(stored(&key, a).firstSeen, topic_date);

    // new episode: the hash changes, the topic date does not
    let before = time::now() - Duration::seconds(2);
    fdb::add_or_update(&[row("rutor", a, H2)]);
    let seen = stored(&key, a);
    assert_eq!(seen.createTime, topic_date);
    assert!(seen.firstSeen >= before, "{}", seen.firstSeen);

    // later runs, another tracker with the same torrent, a row carrying a foreign time:
    // one answer per infohash
    fdb::add_or_update(&[row("rutor", a, H2)]);
    assert_eq!(stored(&key, a).firstSeen, seen.firstSeen);
    let mut foreign = row("kinozal", b, H2);
    foreign.firstSeen = Utc.with_ymd_and_hms(2020, 5, 5, 0, 0, 0).unwrap();
    fdb::add_or_update(&[foreign]);
    assert_eq!(stored(&key, b).firstSeen, seen.firstSeen);

    // back to the first torrent: its time is the original one, not "now"
    fdb::add_or_update(&[row("rutor", a, H1)]);
    assert_eq!(stored(&key, a).firstSeen, topic_date);

    // a row that predates the store is stamped from its topic date when next written
    let w = fdb::open_write(&key).unwrap();
    w.modify(|rows| {
        rows[b].firstSeen = time::min();
        rows[b].magnet = "magnet:?xt=urn:btih:3333333333333333333333333333333333333333".into();
        true
    });
    drop(w);
    let mut legacy = row("kinozal", b, "3333333333333333333333333333333333333333");
    legacy.sid = 7;
    fdb::add_or_update(&[legacy]);
    assert_eq!(stored(&key, b).firstSeen, topic_date);

    // a replacement that also renames the topic lands in another bucket as a new row: it
    // is still a replacement, not a topic that old
    let c = "https://rutor.test/torrent/777/show";
    fdb::add_or_update(&[row("rutor", c, "4444444444444444444444444444444444444444")]);
    assert_eq!(stored(&key, c).firstSeen, topic_date);
    let mut moved = row("rutor", c, "5555555555555555555555555555555555555555");
    moved.name = "First Seen Show Renamed".into();
    moved.originalname = moved.name.clone();
    let moved_key = fdb::key_for_torrent(&moved.name, &moved.originalname);
    let before = time::now() - Duration::seconds(2);
    fdb::add_or_update(&[moved.clone()]);
    assert!(!fdb::open_read(&key, false, false).contains_key(c));
    assert!(stored(&moved_key, c).firstSeen >= before);
    // a rename alone keeps the torrent's time
    moved.name = "First Seen Show Renamed Again".into();
    moved.originalname = moved.name.clone();
    let again_key = fdb::key_for_torrent(&moved.name, &moved.originalname);
    let seen = stored(&moved_key, c).firstSeen;
    fdb::add_or_update(&[moved]);
    assert_eq!(stored(&again_key, c).firstSeen, seen);

    // the field survives the shard file and stays out of rows that have none
    let on_disk = fdb::read_shard(&fdb::path_for_key(&key)).unwrap();
    assert_eq!(on_disk[a].firstSeen, topic_date);
    let bare = serde_json::to_string(&TorrentDetails::default()).unwrap();
    assert!(!bare.contains("firstSeen"), "{bare}");

    std::env::set_current_dir(original).unwrap();
    let _ = std::fs::remove_dir_all(dir);
}
