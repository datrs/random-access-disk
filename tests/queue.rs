//! Operations on a file run one at a time, in the order they were created, whichever of their
//! futures is polled and whether or not the others ever are.

use std::{
    future::Future,
    pin::pin,
    sync::{
        Arc,
        atomic::{AtomicBool, Ordering},
    },
    task::{Context, Poll, Wake, Waker},
    time::Duration,
};

use random_access_disk::RandomAccessDisk;
use random_access_storage::{Bytes, RandomAccess};

const PATIENCE: Duration = Duration::from_secs(5);

async fn storage(name: &str) -> (RandomAccessDisk, tempfile::TempPath) {
    let path = tempfile::Builder::new()
        .prefix(name)
        .tempfile()
        .unwrap()
        .into_temp_path();
    let storage = RandomAccessDisk::open(path.to_path_buf()).await.unwrap();
    (storage, path)
}

/// Poll `future` once, with a waker that does nothing, as a caller that then stops.
fn poll_once<F: Future>(future: std::pin::Pin<&mut F>) -> Poll<F::Output> {
    future.poll(&mut Context::from_waker(Waker::noop()))
}

/// An operation polled once and then left alone has started its IO. The next operation still
/// finishes: polling it runs the first one too.
#[tokio::test]
async fn an_operation_polled_once_and_abandoned_does_not_block_the_next() {
    let (storage, _path) = storage("paused").await;
    storage
        .write(0, Bytes::from_static(b"hello"))
        .await
        .unwrap();

    let mut paused_read = pin!(storage.read(0, 5));
    assert!(
        poll_once(paused_read.as_mut()).is_pending(),
        "precondition: the read is waiting on IO"
    );

    tokio::time::timeout(PATIENCE, storage.write(5, Bytes::from_static(b" world")))
        .await
        .expect("the write waited forever behind the paused read")
        .unwrap();
    assert_eq!(paused_read.await.unwrap(), b"hello");
}

/// An operation never polled at all still runs before one created after it.
#[tokio::test]
async fn an_operation_never_polled_still_runs_before_later_ones() {
    let (storage, _path) = storage("never-polled").await;
    let _never_polled_write = storage.write(0, Bytes::from_static(b"first"));

    let read = tokio::time::timeout(PATIENCE, storage.read(0, 5))
        .await
        .expect("the read never finished")
        .expect("the write created first should have run first");
    assert_eq!(read, b"first");
}

/// Operations run in the order they were created, not the order they are polled in.
#[tokio::test]
async fn operations_run_in_creation_order_whatever_order_they_are_polled_in() {
    let (storage, _path) = storage("order").await;
    let first = storage.write(0, Bytes::from_static(b"aaaaa"));
    let second = storage.write(0, Bytes::from_static(b"bbbbb"));

    second.await.unwrap();
    first.await.unwrap();
    assert_eq!(storage.read(0, 5).await.unwrap(), b"bbbbb");
}

/// A dropped operation still runs, so a write is not lost because nobody waited for it.
#[tokio::test]
async fn a_dropped_write_still_happens() {
    let (storage, _path) = storage("dropped").await;
    drop(storage.write(0, Bytes::from_static(b"kept")));
    assert_eq!(storage.read(0, 4).await.unwrap(), b"kept");
}

/// A waker that records being woken.
#[derive(Default)]
struct Recorder(AtomicBool);

impl Wake for Recorder {
    fn wake(self: Arc<Self>) {
        self.0.store(true, Ordering::SeqCst);
    }
}

/// The task that drives the queue may stop as soon as its own operation is done, while the
/// next one is still waiting on IO. The task waiting on that next one must still be woken.
#[tokio::test]
async fn a_waiting_task_is_woken_after_another_task_stops_driving() {
    let (storage, _path) = storage("handover").await;
    storage
        .write(0, Bytes::from_static(b"hello"))
        .await
        .unwrap();
    let mut first = pin!(storage.read(0, 5));
    let mut second = pin!(storage.read(0, 5));

    // The second's task polls once: that starts the first, which waits on IO.
    let second_task = Arc::new(Recorder::default());
    let second_waker = Waker::from(second_task.clone());
    let pending = second
        .as_mut()
        .poll(&mut Context::from_waker(&second_waker));
    assert!(
        pending.is_pending(),
        "precondition: the first read is waiting on IO"
    );

    // The first's task polls until its read is done, which starts the second, then stops.
    let first_waker = Waker::from(Arc::new(Recorder::default()));
    let deadline = tokio::time::Instant::now() + PATIENCE;
    let first_read = loop {
        if let Poll::Ready(read) = first.as_mut().poll(&mut Context::from_waker(&first_waker)) {
            break read.unwrap();
        }
        assert!(
            tokio::time::Instant::now() < deadline,
            "the first read never finished"
        );
        tokio::time::sleep(Duration::from_millis(1)).await;
    };
    assert_eq!(first_read, b"hello");

    // Nobody polls now. When the second read's IO is ready, its task must hear of it.
    while !second_task.0.load(Ordering::SeqCst) {
        assert!(
            tokio::time::Instant::now() < deadline,
            "the second read's task was never woken"
        );
        tokio::time::sleep(Duration::from_millis(1)).await;
    }
    let read = loop {
        if let Poll::Ready(read) = second
            .as_mut()
            .poll(&mut Context::from_waker(&second_waker))
        {
            break read.unwrap();
        }
        assert!(
            tokio::time::Instant::now() < deadline,
            "the second read never finished"
        );
        tokio::time::sleep(Duration::from_millis(1)).await;
    };
    assert_eq!(read, b"hello");
}
