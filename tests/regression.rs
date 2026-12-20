use random_access_disk as rad;
use random_access_storage::{Bytes, RandomAccess};
use std::env;
use tempfile::Builder;

use tokio::test as async_test;

#[async_test]
// postmortem: read_exact wasn't behaving like we hoped, so we had to switch
// back to `.read()` and disable clippy for that rule specifically.
async fn regress_1() {
    let dir = Builder::new()
        .prefix("random-access-disk")
        .tempdir()
        .unwrap();
    let file = rad::RandomAccessDisk::open(dir.path().join("regression-1.db"))
        .await
        .unwrap();
    file.write(27, Bytes::from_static(b"")).await.unwrap();
    file.read(13, 5).await.unwrap();
}

#[async_test]
// postmortem: accessing the same file twice would fail, so we had to switch to
// from `.create_new()` to `.create()`.
//
// NOTE: test needs to be run twice in a row to trigger regression. I'm sorry.
async fn regress_2() {
    let mut dir = env::temp_dir();
    dir.push("regression-2.db");
    let file = rad::RandomAccessDisk::open(dir).await.unwrap();
    file.write(27, Bytes::from_static(b"")).await.unwrap();
}

#[async_test]
// postmortem: `tokio::fs::File` reads at most 2 MiB per call. We called `.read()` once and ignored
// how much it read, so the rest of a larger read came back as zeroes.
async fn reads_larger_than_tokio_reads_at_once_are_complete() {
    let dir = Builder::new()
        .prefix("random-access-disk")
        .tempdir()
        .unwrap();
    let file = rad::RandomAccessDisk::open(dir.path().join("large-read.db"))
        .await
        .unwrap();
    // 251 is prime, so a chunk read into the wrong place does not match.
    let data: Vec<u8> = (0..5 * 1024 * 1024).map(|i| (i % 251) as u8).collect();
    file.write(3, Bytes::from(data.clone())).await.unwrap();
    let read = file.read(3, data.len() as u64).await.unwrap();
    // Not assert_eq, which would print megabytes.
    assert!(read == data, "the read does not match what was written");
}
