//! A lock-free bitmap on top of an arbitrary backing store.
//!
//! All operations take `&self` and are single atomic operations on the
//! 64-bit word that holds the bit, so an [`OwnedBitmap`] can be shared across
//! threads (e.g. via `Arc`) without locking.
//!
//! Built-in stores: [`MmapMut`] (see [`MmapBitmap`]), `Vec<u64>` and
//! `Vec<AtomicU64>`. Other stores can implement [`BitmapStore`].
//!
//! Bit `i` lives in word `i / 64` at bit position `i % 64`. Words are stored
//! in native byte order, so a file's layout differs between little- and
//! big-endian machines.
//!
//! All atomics use `Relaxed` ordering: each bit is consistent on its own,
//! but setting a bit does not publish any other memory to the thread that
//! reads it.

use std::{
	fs::File,
	io,
	ptr::NonNull,
	sync::atomic::{AtomicU64, Ordering},
};

use memmap2::{MmapMut, MmapOptions};

// ###############################################################
// # CONSTANTS

/// Bits per word.
const WORD_BITS: usize = u64::BITS as usize;
/// Bytes per word.
const WORD_BYTES: usize = size_of::<u64>();
/// Required alignment of a bitmap's offset inside a file: the I/O block size,
/// so the bitmap never shares a block with the data in front of it.
const IO_BLOCK: u64 = 4096;

// ###############################################################

/// A memory region an [`OwnedBitmap`] can be built on.
///
/// A plain `AsRef<[u8]>` bound would not be enough: writing (even
/// atomically) through memory obtained from a `&[u8]` is undefined
/// behaviour. Instead, [`OwnedBitmap::new`] calls [`memory`](Self::memory) once,
/// with exclusive access, and from then on accesses that memory only
/// atomically.
///
/// # Safety
/// Implementors guarantee that the memory returned by `memory`
/// - is valid for reads and writes of the returned number of bytes,
/// - stays valid and at the same address for as long as the store lives,
///   even when the store is moved, and
/// - is not read or written through references by the store afterwards,
///   neither in [`flush`](Self::flush) nor in `Drop`.
pub unsafe trait BitmapStore {
	/// Returns a pointer to the memory and its size in bytes.
	fn memory(&mut self) -> (NonNull<u8>, usize);

	/// Persists the first `bytes` bytes, if the store is backed by something
	/// persistent. Does nothing by default.
	fn flush(&self, bytes: usize) -> io::Result<()> {
		let _ = bytes;
		Ok(())
	}
}

// SAFETY: a `Vec`'s heap buffer does not move when the `Vec` moves (it holds
// a raw pointer, not a reference), and it is never resized here.
unsafe impl BitmapStore for Vec<u64> {
	fn memory(&mut self) -> (NonNull<u8>, usize) {
		let bytes = self.len() * WORD_BYTES;
		(NonNull::new(self.as_mut_ptr()).unwrap().cast(), bytes)
	}
}

// SAFETY: as for `Vec<u64>`.
unsafe impl BitmapStore for Vec<AtomicU64> {
	fn memory(&mut self) -> (NonNull<u8>, usize) {
		let bytes = self.len() * WORD_BYTES;
		(NonNull::new(self.as_mut_ptr()).unwrap().cast(), bytes)
	}
}

// SAFETY: the mapping does not move when the `MmapMut` moves (it holds a raw
// pointer). `flush_range` and `Drop` pass that raw pointer to
// `msync`/`munmap` without creating references to the memory.
// (`MmapMut::flush` is not used: it calls `len()` through `Deref`, which
// would create a `&[u8]` while other threads write.)
unsafe impl BitmapStore for MmapMut {
	fn memory(&mut self) -> (NonNull<u8>, usize) {
		let bytes: &mut [u8] = self;
		let len = bytes.len();
		(NonNull::from(bytes).cast(), len)
	}

	fn flush(&self, bytes: usize) -> io::Result<()> {
		if bytes == 0 {
			return Ok(());
		}
		self.flush_range(0, bytes)
	}
}

/// A bitmap that owns its backing store (as opposed to a view borrowing one).
pub struct OwnedBitmap<S> {
	/// Kept alive (and otherwise only used for `flush`) so `words` stays valid.
	store: S,
	/// Start of the store's memory, viewed as atomic words.
	words: NonNull<AtomicU64>,
	/// Number of words the bits occupy.
	word_count: usize,
	/// Number of bits.
	len: usize,
}

/// A bitmap stored in a memory-mapped file.
pub type MmapBitmap = OwnedBitmap<MmapMut>;

// SAFETY: `words` points into memory owned by `store` and is only accessed
// atomically, so the bitmap is as thread safe as the store itself. Sync also
// needs `S: Sync` because `flush` calls into `&S`.
unsafe impl<S: Send> Send for OwnedBitmap<S> {}
unsafe impl<S: Sync> Sync for OwnedBitmap<S> {}

impl<S: BitmapStore> OwnedBitmap<S> {
	/// Wraps a store as a bitmap with `len` bits. Its current contents are
	/// taken as the bits. Trailing bytes that do not form a whole word are
	/// not used.
	///
	/// # Panics
	/// Panics if the store's memory is not 8-byte aligned or is too small
	/// for `len` bits.
	pub fn new(mut store: S, len: usize) -> Self {
		let (ptr, bytes) = store.memory();
		let word_count = len.div_ceil(WORD_BITS);
		assert!(
			bytes / WORD_BYTES >= word_count,
			"store has {bytes} bytes, but {len} bits need {} bytes",
			word_count * WORD_BYTES
		);
		let words = if word_count == 0 {
			NonNull::dangling()
		} else {
			assert!(ptr.cast::<AtomicU64>().is_aligned(), "store memory is not aligned for u64 words");
			ptr.cast()
		};
		Self {
			store,
			words,
			word_count,
			len,
		}
	}

	/// Returns the word holding bit `index` and the mask of that bit within it.
	///
	/// # Panics
	/// Panics if `index >= self.len()`.
	#[inline]
	#[track_caller]
	fn word(&self, index: usize) -> (&AtomicU64, u64) {
		assert!(index < self.len, "bit index {index} out of bounds (len {})", self.len);
		let word_index = index / WORD_BITS;
		debug_assert!(word_index < self.word_count);
		// SAFETY: per the `BitmapStore` contract the memory is valid for
		// reads and writes while `store` lives and is accessed by nothing
		// but these atomics. `new` checked alignment and that it holds
		// `word_count` words, and `index < len` keeps us in bounds.
		let word = unsafe { self.words.add(word_index).as_ref() };
		(word, 1u64 << (index % WORD_BITS))
	}

	/// Returns the bit value.
	///
	/// # Panics
	/// Panics if `index >= self.len()`.
	#[inline]
	#[track_caller]
	pub fn get(&self, index: usize) -> bool {
		let (word, mask) = self.word(index);
		word.load(Ordering::Relaxed) & mask != 0
	}

	/// Atomically sets a bit to `value` and returns its previous value.
	///
	/// If several threads race to set the same bit to `true`, exactly one
	/// of them gets `false` back.
	///
	/// # Panics
	/// Panics if `index >= self.len()`.
	#[inline]
	#[track_caller]
	pub fn set(&self, index: usize, value: bool) -> bool {
		let (word, mask) = self.word(index);
		let old = if value {
			word.fetch_or(mask, Ordering::Relaxed)
		} else {
			word.fetch_and(!mask, Ordering::Relaxed)
		};
		old & mask != 0
	}

	/// Returns the number of bits.
	pub fn len(&self) -> usize {
		self.len
	}

	/// Returns whether the bitmap has no bits.
	pub fn is_empty(&self) -> bool {
		self.len == 0
	}

	/// Persists the bits, e.g. `msync` for a memory map.
	pub fn flush(&self) -> io::Result<()> {
		self.store.flush(self.word_count * WORD_BYTES)
	}
}

impl OwnedBitmap<MmapMut> {
	/// Maps `file` as a bitmap with `len` bits, starting `offset` bytes from
	/// the start of the file. Existing contents are kept; the file is grown
	/// if it ends before `offset` plus the bitmap's size.
	///
	/// The file must be opened for reading and writing. `offset` must be a
	/// multiple of 4096 (the I/O block size); it does not need to be
	/// page-aligned. The map stays valid after `file` is closed. Other
	/// processes may map the same file, as long as they also only access the
	/// bitmap's bytes atomically.
	///
	/// # Errors
	/// Returns [`io::ErrorKind::InvalidInput`] if `offset` is not a multiple
	/// of 4096 or `offset` plus the bitmap's size overflows, and any error
	/// from resizing or mapping the file.
	pub fn open(file: &File, offset: u64, len: usize) -> io::Result<Self> {
		if !offset.is_multiple_of(IO_BLOCK) {
			return Err(io::Error::new(
				io::ErrorKind::InvalidInput,
				format!("offset {offset} is not a multiple of {IO_BLOCK}"),
			));
		}
		let size = len.div_ceil(WORD_BITS) * WORD_BYTES;
		let end = offset
			.checked_add(size as u64)
			.ok_or_else(|| io::Error::new(io::ErrorKind::InvalidInput, "offset + size overflows"))?;

		if file.metadata()?.len() < end {
			file.set_len(end)?;
		}

		// SAFETY: the usual memmap caveat applies: the mapped bytes must not
		// be truncated away or modified non-atomically by others while
		// mapped. memmap2 maps from the page boundary below `offset` and
		// advances the pointer by `offset % page_size`, so the pointer is
		// u64-aligned because `offset` is a multiple of 4096 (checked above).
		let mmap = unsafe { MmapOptions::new().offset(offset).len(size).map_mut(file)? };

		Ok(Self::new(mmap, len))
	}
}

#[cfg(test)]
mod tests {
	use std::{fs::OpenOptions, path::PathBuf, sync::atomic::AtomicUsize};

	use super::*;

	/// A temp file path that is removed again on drop.
	struct TempPath(PathBuf);

	impl TempPath {
		/// A path in the temp directory, unique per process and `name`.
		fn new(name: &str) -> Self {
			Self(std::env::temp_dir().join(format!("bitmap-{}-{name}.bin", std::process::id())))
		}
	}

	/// Opens the file read-write, creating it if needed.
	fn rw(path: &TempPath) -> File {
		OpenOptions::new()
			.read(true)
			.write(true)
			.create(true)
			.truncate(false)
			.open(&path.0)
			.unwrap()
	}

	impl Drop for TempPath {
		fn drop(&mut self) {
			let _ = std::fs::remove_file(&self.0);
		}
	}

	/// Runs the basic operations on a 100-bit bitmap.
	fn exercise<S: BitmapStore>(bm: &OwnedBitmap<S>) {
		assert_eq!(bm.len(), 100);
		assert!(!bm.is_empty());

		assert!(!bm.set(0, true));
		assert!(bm.set(0, true));
		assert!(!bm.set(63, true));
		assert!(!bm.set(64, true));
		assert!(!bm.set(99, true));
		assert!(bm.get(0) && bm.get(63) && bm.get(64) && bm.get(99));
		assert!(!bm.get(1) && !bm.get(65));

		assert!(bm.set(63, false));
		assert!(!bm.set(63, false));
		assert!(!bm.get(63));
	}

	#[test]
	fn all_stores() {
		exercise(&OwnedBitmap::new((0..2).map(|_| AtomicU64::new(0)).collect::<Vec<_>>(), 100));
		exercise(&OwnedBitmap::new(vec![0u64; 2], 100));
		exercise(&OwnedBitmap::new(MmapMut::map_anon(16).unwrap(), 100));
		let path = TempPath::new("basic");
		exercise(&MmapBitmap::open(&rw(&path), 0, 100).unwrap());
	}

	#[test]
	fn wraps_existing_contents() {
		let bm = OwnedBitmap::new(vec![0b101u64, 1], 128);
		assert!(bm.get(0) && !bm.get(1) && bm.get(2) && bm.get(64));
	}

	#[test]
	fn persists_across_reopen() {
		let path = TempPath::new("reopen");
		{
			let bm = MmapBitmap::open(&rw(&path), 0, 200).unwrap();
			bm.set(3, true);
			bm.set(150, true);
			bm.flush().unwrap();
		}
		assert_eq!(std::fs::metadata(&path.0).unwrap().len(), 32); // 4 words

		// Reopening with a larger length grows the file and keeps the bits.
		let bm = MmapBitmap::open(&rw(&path), 0, 1000).unwrap();
		assert!(bm.get(3) && bm.get(150));
		assert!(!bm.get(4) && !bm.get(999));
		assert_eq!(std::fs::metadata(&path.0).unwrap().len(), 128); // 16 words
	}

	#[test]
	fn open_at_offset() {
		let path = TempPath::new("offset");
		let file = rw(&path);
		// A block-aligned offset with a 3-byte header before it.
		file.set_len(3).unwrap();
		std::fs::write(&path.0, b"hdr").unwrap();

		let bm = MmapBitmap::open(&file, 4096, 128).unwrap();
		// Grown to offset + 2 words; the header is untouched.
		assert_eq!(file.metadata().unwrap().len(), 4112);
		bm.set(0, true);
		bm.set(127, true);
		bm.flush().unwrap();
		drop(bm);

		let bytes = std::fs::read(&path.0).unwrap();
		assert_eq!(&bytes[..3], b"hdr");
		assert!(bytes[3..4096].iter().all(|&b| b == 0));
		let w0 = u64::from_ne_bytes(bytes[4096..4104].try_into().unwrap());
		let w1 = u64::from_ne_bytes(bytes[4104..4112].try_into().unwrap());
		assert_eq!((w0, w1), (1, 1 << 63));

		// Reopening at the same offset sees the bits.
		let bm = MmapBitmap::open(&file, 4096, 128).unwrap();
		assert!(bm.get(0) && bm.get(127) && !bm.get(1));
	}

	#[test]
	fn open_rejects_misaligned_offset() {
		let path = TempPath::new("offset-misaligned");
		// word-aligned but not block-aligned
		let err = MmapBitmap::open(&rw(&path), 1000, 64).err().unwrap();
		assert_eq!(err.kind(), io::ErrorKind::InvalidInput);
	}

	#[test]
	fn empty_bitmaps() {
		let path = TempPath::new("empty");
		let bm = MmapBitmap::open(&rw(&path), 0, 0).unwrap();
		assert!(bm.is_empty());
		bm.flush().unwrap();
		assert!(OwnedBitmap::new(Vec::<AtomicU64>::new(), 0).is_empty());
		assert!(OwnedBitmap::new(Vec::<u64>::new(), 0).is_empty());
	}

	#[test]
	fn concurrent_set_has_exactly_one_winner_per_bit() {
		const BITS: usize = 4096;
		const THREADS: usize = 8;
		let path = TempPath::new("race");
		let bm = MmapBitmap::open(&rw(&path), 0, BITS).unwrap();
		let wins = AtomicUsize::new(0);

		std::thread::scope(|s| {
			for t in 0..THREADS {
				let (bm, wins) = (&bm, &wins);
				s.spawn(move || {
					// Different start offsets so the threads collide on the same words.
					for i in 0..BITS {
						if !bm.set((i + t * 97) % BITS, true) {
							wins.fetch_add(1, Ordering::Relaxed);
						}
					}
				});
			}
		});

		assert_eq!(wins.load(Ordering::Relaxed), BITS);
		assert!((0..BITS).all(|i| bm.get(i)));
	}

	#[test]
	fn read_only_file_is_rejected() {
		let path = TempPath::new("readonly");
		rw(&path).set_len(8).unwrap();
		let file = File::open(&path.0).unwrap();
		assert!(MmapBitmap::open(&file, 0, 64).is_err());
	}

	#[test]
	#[should_panic(expected = "need 16 bytes")]
	fn store_too_small_panics() {
		OwnedBitmap::new(vec![0u64; 1], 65);
	}

	#[test]
	#[should_panic(expected = "not aligned")]
	fn misaligned_store_panics() {
		// A map at a non-multiple-of-8 offset into the page.
		let path = TempPath::new("misaligned");
		let file = rw(&path);
		file.set_len(64).unwrap();
		let mmap = unsafe { MmapOptions::new().offset(4).len(16).map_mut(&file) }.unwrap();
		OwnedBitmap::new(mmap, 64);
	}

	#[test]
	#[should_panic(expected = "out of bounds")]
	fn get_out_of_bounds_panics() {
		OwnedBitmap::new(vec![0u64; 1], 10).get(10);
	}

	#[test]
	#[should_panic(expected = "out of bounds")]
	fn set_out_of_bounds_panics() {
		OwnedBitmap::new(vec![0u64; 1], 10).set(10, true);
	}

	#[test]
	fn is_send_and_sync() {
		fn check<T: Send + Sync>() {}
		check::<MmapBitmap>();
		check::<OwnedBitmap<Vec<u64>>>();
		check::<OwnedBitmap<Vec<AtomicU64>>>();
	}
}
