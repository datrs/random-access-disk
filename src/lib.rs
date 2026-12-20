#![forbid(missing_docs)]
#![cfg_attr(test, deny(warnings))]
#![doc(test(attr(deny(warnings))))]

//! # Continuously read and write to disk, using random offsets and lengths
//! [RandomAccessDisk] is a complete implementation of [random-access-storage](https://docs.rs/random-access-storage)
//! for in-memory storage.
//!
//! See also [random-access-memory](https://docs.rs/random-access-memory) for in-memory storage
//! that can be swapped with this.
//!
//! ## Features
//!
//! ### `sparse` (default)
//!
//! Deleting may create sparse files, on by default. Creation of sparse files is tested on OSX, linux and Windows.
//!
//! **NB**: If this is on, `unsafe` code is used to make direct platform-specific calls!
//!
//! ## Examples
//!
//! Reading, writing, deleting and truncating:
//!
//! ```
//! # tokio_test::block_on(async {
//! # example().await;
//! # });
//! # async fn example() {
//! use random_access_disk::RandomAccessDisk;
//! use random_access_storage::{Bytes, RandomAccess};
//!
//! let path = tempfile::Builder::new()
//!     .prefix("basic")
//!     .tempfile()
//!     .unwrap()
//!     .into_temp_path();
//! let storage = RandomAccessDisk::open(path.to_path_buf()).await.unwrap();
//! storage
//!     .write(0, Bytes::from_static(b"hello"))
//!     .await
//!     .unwrap();
//! storage
//!     .write(5, Bytes::from_static(b" world"))
//!     .await
//!     .unwrap();
//! assert_eq!(storage.read(0, 11).await.unwrap(), b"hello world");
//! assert_eq!(storage.len(), 11);
//! storage.del(5, 2).await.unwrap();
//! assert_eq!(storage.read(5, 2).await.unwrap(), [0, 0]);
//! assert_eq!(storage.len(), 11);
//! storage.truncate(2).await.unwrap();
//! assert_eq!(storage.len(), 2);
//! storage.truncate(5).await.unwrap();
//! assert_eq!(storage.len(), 5);
//! assert_eq!(storage.read(0, 5).await.unwrap(), [b'h', b'e', 0, 0, 0]);
//! # }
//! ```
//!
//! In order to get benefits from the swappable interface, you will
//! in most cases want to use generic functions for storage manipulation:
//!
//! ```
//! # tokio_test::block_on(async {
//! # example().await;
//! # });
//! # async fn example() {
//! use random_access_storage::{Bytes, RandomAccess};
//! use random_access_disk::RandomAccessDisk;
//! use std::fmt::Debug;
//!
//! let path = tempfile::Builder::new().prefix("swappable").tempfile().unwrap().into_temp_path();
//! let storage = RandomAccessDisk::open(path.to_path_buf()).await.unwrap();
//! write_hello_world(&storage).await;
//! assert_eq!(read_hello_world(&storage).await, b"hello world");
//!
//! /// Write with swappable storage
//! async fn write_hello_world<T>(storage: &T)
//! where T: RandomAccess + Debug + Send,
//! {
//!   storage.write(0, Bytes::from_static(b"hello")).await.unwrap();
//!   storage.write(5, Bytes::from_static(b" world")).await.unwrap();
//! }
//!
//! /// Read with swappable storage
//! async fn read_hello_world<T>(storage: &T) -> Vec<u8>
//! where T: RandomAccess + Debug + Send,
//! {
//!   storage.read(0, 11).await.unwrap()
//! }
//! # }

use random_access_storage::{BoxFuture, Bytes, RandomAccess, RandomAccessError};
use std::{
    collections::{HashMap, HashSet, VecDeque},
    future::Future,
    io::SeekFrom,
    path,
    pin::Pin,
    sync::{
        Arc,
        atomic::{AtomicU64, Ordering},
    },
    task::{Context, Poll, Wake, Waker},
};
use tokio::{
    fs::{self, OpenOptions},
    io::{AsyncReadExt, AsyncSeekExt, AsyncWriteExt},
};

#[cfg(all(
    feature = "sparse",
    any(
        target_os = "linux",
        target_os = "android",
        target_os = "freebsd",
        target_os = "macos",
    )
))]
mod unix;
#[cfg(all(
    feature = "sparse",
    any(
        target_os = "linux",
        target_os = "android",
        target_os = "freebsd",
        target_os = "macos",
    )
))]
use unix::{get_length_and_block_size, set_sparse, trim};

#[cfg(all(feature = "sparse", windows))]
mod windows;
#[cfg(all(feature = "sparse", windows))]
use windows::{get_length_and_block_size, set_sparse, trim};

#[cfg(not(all(
    feature = "sparse",
    any(
        target_os = "linux",
        target_os = "android",
        target_os = "freebsd",
        target_os = "macos",
        windows,
    )
)))]
mod default;

#[cfg(not(all(
    feature = "sparse",
    any(
        target_os = "linux",
        target_os = "android",
        target_os = "freebsd",
        target_os = "macos",
        windows,
    )
)))]
use default::{get_length_and_block_size, set_sparse, trim};

/// The file and what is known about it. Owned by whichever operation is running.
#[derive(Debug)]
struct DiskInner {
    file: fs::File,
    length: u64,
    block_size: u64,
    auto_sync: bool,
}

impl DiskInner {
    async fn write(&mut self, offset: u64, data: &[u8]) -> Result<(), RandomAccessError> {
        self.file.seek(SeekFrom::Start(offset)).await?;
        self.file.write_all(data).await?;
        if self.auto_sync {
            self.file.sync_all().await?;
        }
        self.length = self.length.max(offset + data.len() as u64);
        Ok(())
    }

    // NOTE(yw): files on disk might be sparse, and sometimes you might want to read a bit of
    // memory to check if it's formatted or not. Returning zero'd out memory seems like an OK
    // thing to do. We should probably come back to this at a future point, and determine
    // whether it's okay to return a fully zero'd out slice. It's a bit weird, because we're
    // replacing empty data with actual zeroes - which does not reflect the state of the world.
    async fn read(&mut self, offset: u64, length: u64) -> Result<Vec<u8>, RandomAccessError> {
        if offset + length > self.length {
            return Err(RandomAccessError::OutOfBounds {
                offset,
                end: Some(offset + length),
                length: self.length,
            });
        }
        let mut buffer = vec![0; length as usize];
        self.file.seek(SeekFrom::Start(offset)).await?;
        // One `read` may return less than asked for: tokio reads at most 2 MiB at a time. Not
        // `read_exact`, because `self.length` can be past the end of the file (an empty write
        // beyond it), and what is not there reads as zeroes.
        let mut filled = 0;
        while filled < buffer.len() {
            let bytes_read = self.file.read(&mut buffer[filled..]).await?;
            if bytes_read == 0 {
                break;
            }
            filled += bytes_read;
        }
        Ok(buffer)
    }

    async fn del(&mut self, offset: u64, length: u64) -> Result<(), RandomAccessError> {
        if offset > self.length {
            return Err(RandomAccessError::OutOfBounds {
                offset,
                end: None,
                length: self.length,
            });
        };
        if length == 0 {
            return Ok(());
        }
        // Delete is truncate if up to the current length or more is deleted
        if offset + length >= self.length {
            return self.truncate(offset).await;
        }
        trim(&mut self.file, offset, length, self.block_size).await?;
        if self.auto_sync {
            self.file.sync_all().await?;
        }
        Ok(())
    }

    async fn truncate(&mut self, length: u64) -> Result<(), RandomAccessError> {
        self.length = length;
        self.file.set_len(length).await?;
        if self.auto_sync {
            self.file.sync_all().await?;
        }
        Ok(())
    }

    async fn sync_all(&mut self) -> Result<(), RandomAccessError> {
        if !self.auto_sync {
            self.file.sync_all().await?;
        }
        Ok(())
    }
}

/// What an operation returns: bytes for a read, nothing for the rest.
enum Output {
    Nothing,
    Bytes(Vec<u8>),
}

type OperationResult = Result<Output, RandomAccessError>;
/// An operation in progress. It owns the file while it runs and hands it back with its result.
type RunningOperation = BoxFuture<(DiskInner, OperationResult)>;
/// An operation not started yet: given the file, it starts.
type QueuedOperation = Box<dyn FnOnce(DiskInner) -> RunningOperation + Send>;
type OperationId = u64;

/// Every operation on the file, run one at a time in the order they were created.
///
/// File operations must not interleave: a read or write is a seek and then the read or write,
/// and the file has one position. So they run strictly one after another, as JS
/// random-access-storage's queue runs them. Whoever polls any operation's future drives the
/// queue from the front: the operation in progress, then the next, and so on. Nobody can wedge
/// the file by creating an operation and then not polling it, or polling it once and stopping,
/// because the next operation's future runs it.
struct OperationQueue {
    /// The file, while no operation is running.
    idle_file: Option<DiskInner>,
    running: Option<(OperationId, RunningOperation)>,
    queued: VecDeque<(OperationId, QueuedOperation)>,
    next_id: OperationId,
    /// Results whose futures have not collected them yet.
    finished: HashMap<OperationId, OperationResult>,
    /// Operations whose futures were dropped. They still run, in order, so a write still
    /// lands; their results are thrown away.
    abandoned: HashSet<OperationId>,
}

impl OperationQueue {
    fn enqueue(&mut self, operation: QueuedOperation) -> OperationId {
        let id = self.next_id;
        self.next_id += 1;
        self.queued.push_back((id, operation));
        id
    }

    /// Run operations from the front of the queue until one is waiting on IO or none are left.
    /// `cx` must wake every task waiting on an operation, not just the caller: the caller may
    /// stop polling once its own operation is done, while the next one is still running.
    fn drive(&mut self, cx: &mut Context<'_>, waiters: &Waiters) {
        loop {
            if self.running.is_none() {
                let Some((id, start)) = self.queued.pop_front() else {
                    return;
                };
                let file = self
                    .idle_file
                    .take()
                    .expect("the file is idle when nothing is running");
                self.running = Some((id, start(file)));
            }
            let (id, running) = self.running.as_mut().expect("just made sure");
            let Poll::Ready((file, result)) = running.as_mut().poll(cx) else {
                return;
            };
            let id = *id;
            self.running = None;
            self.idle_file = Some(file);
            if self.abandoned.remove(&id) {
                continue;
            }
            self.finished.insert(id, result);
            waiters.wake(id);
        }
    }
}

/// The task waiting on each unfinished operation. Its own lock rather than the queue's: tokio
/// may wake a task from inside the poll that the queue's lock is held for, and waking must not
/// need that lock.
#[derive(Default)]
struct Waiters(std::sync::Mutex<HashMap<OperationId, Waker>>);

impl Waiters {
    fn register(&self, id: OperationId, waker: &Waker) {
        self.0.lock().unwrap().insert(id, waker.clone());
    }

    fn forget(&self, id: OperationId) {
        self.0.lock().unwrap().remove(&id);
    }

    fn wake(&self, id: OperationId) {
        let waker = self.0.lock().unwrap().get(&id).cloned();
        if let Some(waker) = waker {
            waker.wake();
        }
    }

    fn wake_all(&self) {
        let wakers: Vec<Waker> = self.0.lock().unwrap().values().cloned().collect();
        for waker in wakers {
            waker.wake();
        }
    }
}

/// What the running operation is polled with: when its IO is ready, every waiting task is
/// woken, so whichever of them polls next drives the queue on.
struct WakeEveryWaiter(Arc<Waiters>);

impl Wake for WakeEveryWaiter {
    fn wake(self: Arc<Self>) {
        self.0.wake_all();
    }

    fn wake_by_ref(self: &Arc<Self>) {
        self.0.wake_all();
    }
}

/// What a [RandomAccessDisk] instance and its clones share.
struct Shared {
    queue: std::sync::Mutex<OperationQueue>,
    waiters: Arc<Waiters>,
    wake_every_waiter: Waker,
}

impl Shared {
    fn new(file: DiskInner) -> Self {
        let waiters = Arc::new(Waiters::default());
        Self {
            queue: std::sync::Mutex::new(OperationQueue {
                idle_file: Some(file),
                running: None,
                queued: VecDeque::new(),
                next_id: 0,
                finished: HashMap::new(),
                abandoned: HashSet::new(),
            }),
            wake_every_waiter: Waker::from(Arc::new(WakeEveryWaiter(waiters.clone()))),
            waiters,
        }
    }
}

impl std::fmt::Debug for Shared {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        let queue = self.queue.lock().unwrap();
        f.debug_struct("Shared")
            .field("running", &queue.running.as_ref().map(|(id, _)| id))
            .field("queued", &queue.queued.len())
            .finish_non_exhaustive()
    }
}

/// The future for one queued operation. Polling it drives the whole queue up to its turn.
struct OperationFuture {
    shared: Arc<Shared>,
    id: OperationId,
    done: bool,
}

impl Future for OperationFuture {
    type Output = OperationResult;

    fn poll(mut self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<Self::Output> {
        let shared = self.shared.clone();
        shared.waiters.register(self.id, cx.waker());
        let mut queue = shared.queue.lock().unwrap();
        queue.drive(
            &mut Context::from_waker(&shared.wake_every_waiter),
            &shared.waiters,
        );
        let Some(result) = queue.finished.remove(&self.id) else {
            return Poll::Pending;
        };
        drop(queue);
        shared.waiters.forget(self.id);
        self.done = true;
        Poll::Ready(result)
    }
}

impl Drop for OperationFuture {
    fn drop(&mut self) {
        if self.done {
            return;
        }
        self.shared.waiters.forget(self.id);
        let mut queue = self.shared.queue.lock().unwrap();
        if queue.finished.remove(&self.id).is_none() {
            queue.abandoned.insert(self.id);
        }
    }
}

/// Main constructor.
#[derive(Debug, Clone)]
pub struct RandomAccessDisk {
    #[allow(dead_code)]
    filename: path::PathBuf,
    shared: Arc<Shared>,
    /// Cached length for synchronous reads via [`RandomAccess::len`].
    length: Arc<AtomicU64>,
}

impl RandomAccessDisk {
    /// Create a new (auto-sync) instance to storage at `filename`.
    #[allow(clippy::new_ret_no_self)]
    pub async fn open(
        filename: impl AsRef<path::Path>,
    ) -> Result<RandomAccessDisk, RandomAccessError> {
        Self::builder(filename).build().await
    }

    /// Initialize a builder with storage at `filename`.
    pub fn builder(filename: impl AsRef<path::Path>) -> Builder {
        Builder::new(filename)
    }

    /// Queue `operation` behind every operation created before it, and return its future.
    /// The cached length is updated from the file's when it finishes.
    fn queue<F>(&self, operation: impl FnOnce(DiskInner) -> F + Send + 'static) -> OperationFuture
    where
        F: Future<Output = (DiskInner, OperationResult)> + Send + 'static,
    {
        let length = Arc::clone(&self.length);
        let start: QueuedOperation = Box::new(move |file| {
            let running = operation(file);
            Box::pin(async move {
                let (file, result) = running.await;
                length.store(file.length, Ordering::Relaxed);
                (file, result)
            })
        });
        let id = self.shared.queue.lock().unwrap().enqueue(start);
        OperationFuture {
            shared: self.shared.clone(),
            id,
            done: false,
        }
    }

    /// Queue an operation that returns nothing.
    fn queue_and_forget_output<F>(
        &self,
        operation: impl FnOnce(DiskInner) -> F + Send + 'static,
    ) -> BoxFuture<Result<(), RandomAccessError>>
    where
        F: Future<Output = (DiskInner, Result<(), RandomAccessError>)> + Send + 'static,
    {
        let queued = self.queue(move |file| async move {
            let (file, result) = operation(file).await;
            (file, result.map(|()| Output::Nothing))
        });
        Box::pin(async move { queued.await.map(|_| ()) })
    }
}

impl RandomAccess for RandomAccessDisk {
    fn write(&self, offset: u64, data: Bytes) -> BoxFuture<Result<(), RandomAccessError>> {
        self.queue_and_forget_output(move |mut file| async move {
            let result = file.write(offset, &data).await;
            (file, result)
        })
    }

    fn read(&self, offset: u64, length: u64) -> BoxFuture<Result<Vec<u8>, RandomAccessError>> {
        let queued = self.queue(move |mut file| async move {
            let result = file.read(offset, length).await.map(Output::Bytes);
            (file, result)
        });
        Box::pin(async move {
            match queued.await? {
                Output::Bytes(bytes) => Ok(bytes),
                Output::Nothing => unreachable!("a read returns bytes"),
            }
        })
    }

    fn del(&self, offset: u64, length: u64) -> BoxFuture<Result<(), RandomAccessError>> {
        self.queue_and_forget_output(move |mut file| async move {
            let result = file.del(offset, length).await;
            (file, result)
        })
    }

    fn truncate(&self, length: u64) -> BoxFuture<Result<(), RandomAccessError>> {
        self.queue_and_forget_output(move |mut file| async move {
            let result = file.truncate(length).await;
            (file, result)
        })
    }

    fn len(&self) -> u64 {
        self.length.load(Ordering::Relaxed)
    }

    fn sync_all(&self) -> BoxFuture<Result<(), RandomAccessError>> {
        self.queue_and_forget_output(move |mut file| async move {
            let result = file.sync_all().await;
            (file, result)
        })
    }
}

/// Builder for [RandomAccessDisk]
pub struct Builder {
    filename: path::PathBuf,
    auto_sync: bool,
}

impl Builder {
    /// Create new builder at `path` (with auto-sync true by default).
    pub fn new(filename: impl AsRef<path::Path>) -> Self {
        Self {
            filename: filename.as_ref().into(),
            auto_sync: true,
        }
    }

    /// Set auto-sync.
    // NB: tokio cannot flush on drop (no AsyncDrop yet), so disabling auto_sync
    // means you must call sync_all() explicitly before the value is dropped.
    pub fn auto_sync(mut self, auto_sync: bool) -> Self {
        self.auto_sync = auto_sync;
        self
    }

    /// Build a [RandomAccessDisk] instance
    pub async fn build(self) -> Result<RandomAccessDisk, RandomAccessError> {
        if let Some(dirname) = self.filename.parent() {
            mkdirp::mkdirp(dirname)?;
        }
        let mut file = OpenOptions::new()
            .create(true)
            .truncate(false)
            .read(true)
            .write(true)
            .open(&self.filename)
            .await?;
        file.sync_all().await?;

        set_sparse(&mut file).await?;

        let (length, block_size) = get_length_and_block_size(&file).await?;
        Ok(RandomAccessDisk {
            filename: self.filename,
            shared: Arc::new(Shared::new(DiskInner {
                file,
                length,
                auto_sync: self.auto_sync,
                block_size,
            })),
            length: Arc::new(AtomicU64::new(length)),
        })
    }
}
