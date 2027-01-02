use blade_graphics as gpu;
use std::mem;

/// Olo: a staging chunk is destroyed once this many frames in a row had no
/// use for it. The frames of every window that shares the belt count, so
/// the large pictures that keep coming in one window can be many frames
/// apart. (A large chunk is slow to make again on Intel, whose driver
/// builds it from 2 MB pieces and may wait for them.)
const UNUSED_FRAMES: u64 = 240;

/// Olo: a belt that holds no more than this keeps all of its staging
/// chunks. Text and icons need only a few of 64 KB.
const KEPT_BYTES: u64 = 4 << 20;

struct ReusableBuffer {
    raw: gpu::Buffer,
    size: u64,
}

/// Olo: a chunk that `stage_bytes` puts pieces in. A piece is settled once
/// it is `submitted` or `abandoned`.
struct StagingChunk {
    rb: ReusableBuffer,
    /// Where its free space begins.
    offset: u64,
    /// How many of its pieces aren't settled.
    unsettled: usize,
    /// The last frame that reads it, by its number (`BufferBelt::frames`).
    /// It is 0 if none does.
    reader: u64,
    /// How many frames there had been when a piece of it was last settled.
    used: u64,
}

impl StagingChunk {
    /// Whether nothing in it is needed any more, when the GPU is done with
    /// every frame up to number `done`. Only then is it written over or
    /// destroyed.
    fn is_free(&self, done: u64) -> bool {
        self.unsettled == 0 && self.reader <= done
    }
}

/// Configuration of the Blade belt.
pub struct BufferBeltDescriptor {
    /// Kind of memory to allocate from.
    pub memory: gpu::Memory,
    pub min_chunk_size: u64,
    pub alignment: u64,
}

/// A belt of reusable buffer space.
/// Could be useful for temporary data, such as texture staging areas.
///
/// Olo: there are two ways to use it, each with chunks of its own. All that
/// `alloc` gives out belongs to the frame that `flush` is next told of.
/// What `stage_bytes` gives out is settled piece by piece, so some of it can
/// wait for a later frame and some can be let go before any frame reads it.
pub struct BufferBelt {
    desc: BufferBeltDescriptor,
    buffers: Vec<(ReusableBuffer, gpu::SyncPoint)>,
    active: Vec<(ReusableBuffer, u64)>,
    staging: Vec<StagingChunk>,
    /// Olo: how many frames that read staged pieces were submitted. The
    /// first is number 1.
    frames: u64,
    /// Olo: those of them that the GPU may not be done with, oldest first.
    /// They are always the newest ones, up to number `frames`.
    unfinished: Vec<gpu::SyncPoint>,
}

impl BufferBelt {
    /// Create a new belt.
    pub fn new(desc: BufferBeltDescriptor) -> Self {
        assert_ne!(desc.alignment, 0);
        Self {
            desc,
            buffers: Vec::new(),
            active: Vec::new(),
            staging: Vec::new(),
            frames: 0,
            unfinished: Vec::new(),
        }
    }

    /// Olo: this belt's buffers in a belt of their own, and none left in
    /// this one: for whoever destroys them once the GPU is done with them.
    pub fn take(&mut self) -> Self {
        let BufferBeltDescriptor {
            memory,
            min_chunk_size,
            alignment,
        } = self.desc;
        Self {
            desc: BufferBeltDescriptor {
                memory,
                min_chunk_size,
                alignment,
            },
            buffers: mem::take(&mut self.buffers),
            active: mem::take(&mut self.active),
            staging: mem::take(&mut self.staging),
            frames: self.frames,
            unfinished: mem::take(&mut self.unfinished),
        }
    }

    /// Destroy this belt.
    pub fn destroy(&mut self, gpu: &gpu::Context) {
        for (buffer, _) in self.buffers.drain(..) {
            gpu.destroy_buffer(buffer.raw);
        }
        for (buffer, _) in self.active.drain(..) {
            gpu.destroy_buffer(buffer.raw);
        }
        for chunk in self.staging.drain(..) {
            gpu.destroy_buffer(chunk.rb.raw);
        }
    }

    /// Allocate a region of `size` bytes.
    #[profiling::function]
    pub fn alloc(&mut self, size: u64, gpu: &gpu::Context) -> gpu::BufferPiece {
        for &mut (ref rb, ref mut offset) in self.active.iter_mut() {
            let aligned = offset.next_multiple_of(self.desc.alignment);
            if aligned + size <= rb.size {
                let piece = rb.raw.at(aligned);
                *offset = aligned + size;
                return piece;
            }
        }

        let index_maybe = self
            .buffers
            .iter()
            .position(|(rb, sp)| size <= rb.size && gpu.wait(sp, 0).is_over());
        if let Some(index) = index_maybe {
            let (rb, _) = self.buffers.remove(index);
            let piece = rb.raw.into();
            self.active.push((rb, size));
            return piece;
        }

        let rb = self.make_chunk(size, gpu);
        let piece = rb.raw.into();
        self.active.push((rb, size));
        piece
    }

    /// The size of a chunk made for `size` bytes.
    fn chunk_size(&self, size: u64) -> u64 {
        // Olo: a power of two, so a frame that grows a little each time
        // reuses the chunk it outgrew last time's successor rather than
        // making one exactly its size: `alloc`'s are never freed, and a
        // screen saver whose spiral grew made one a frame (360 MB in
        // half a minute, 2026-11-01). Kept chunks stay within about
        // twice the largest frame's.
        size.max(self.desc.min_chunk_size).next_power_of_two()
    }

    fn make_chunk(&self, size: u64, gpu: &gpu::Context) -> ReusableBuffer {
        let chunk_index = self.buffers.len() + self.active.len() + self.staging.len();
        let size = self.chunk_size(size);
        let raw = gpu.create_buffer(gpu::BufferDesc {
            name: &format!("chunk-{}", chunk_index),
            size,
            memory: self.desc.memory,
        });
        ReusableBuffer { raw, size }
    }

    /// Allocate a region to hold the byte `data` slice contents.
    pub fn alloc_bytes(&mut self, data: &[u8], gpu: &gpu::Context) -> gpu::BufferPiece {
        assert!(!data.is_empty());
        let bp = self.alloc(data.len() as u64, gpu);
        unsafe {
            std::ptr::copy_nonoverlapping(data.as_ptr(), bp.data(), data.len());
        }
        bp
    }

    // SAFETY: T should be zeroable and ordinary data, no references, pointers, cells or other complicated data type.
    /// Allocate a region to hold the typed `data` slice contents.
    pub unsafe fn alloc_typed<T>(&mut self, data: &[T], gpu: &gpu::Context) -> gpu::BufferPiece {
        assert!(!data.is_empty());
        let type_alignment = mem::align_of::<T>() as u64;
        debug_assert_eq!(
            self.desc.alignment % type_alignment,
            0,
            "Type alignment {} is too big",
            type_alignment
        );
        let total_bytes = std::mem::size_of_val(data);
        let bp = self.alloc(total_bytes as u64, gpu);
        unsafe {
            std::ptr::copy_nonoverlapping(data.as_ptr() as *const u8, bp.data(), total_bytes);
        }
        bp
    }

    /// Allocate a region to hold the POD `data` slice contents.
    pub fn alloc_pod<T: bytemuck::Pod>(
        &mut self,
        data: &[T],
        gpu: &gpu::Context,
    ) -> gpu::BufferPiece {
        unsafe { self.alloc_typed(data, gpu) }
    }

    /// Mark the actively used buffers as used by GPU with a given sync point.
    pub fn flush(&mut self, sp: &gpu::SyncPoint) {
        self.buffers
            .extend(self.active.drain(..).map(|(rb, _)| (rb, sp.clone())));
    }

    /// Olo: copies `data` to the GPU's memory for a frame to read. The piece
    /// stays as it is until it is settled, and then until the GPU is done
    /// with the frame that reads it. Settle each piece once, with `submitted`
    /// or `abandoned`.
    pub fn stage_bytes(&mut self, data: &[u8], gpu: &gpu::Context) -> gpu::BufferPiece {
        assert!(!data.is_empty());
        let size = data.len() as u64;
        let index = self.staging_chunk(size, gpu);
        let chunk = &mut self.staging[index];
        let offset = chunk.offset.next_multiple_of(self.desc.alignment);
        chunk.offset = offset + size;
        chunk.unsettled += 1;
        let piece = chunk.rb.raw.at(offset);
        unsafe {
            std::ptr::copy_nonoverlapping(data.as_ptr(), piece.data(), data.len());
        }
        piece
    }

    /// Finds or makes a staging chunk with room for `size` bytes.
    fn staging_chunk(&mut self, size: u64, gpu: &gpu::Context) -> usize {
        let alignment = self.desc.alignment;
        // A chunk over twice the size of one made for this is left alone.
        // Something small in it would keep it from the next large picture,
        // and from being destroyed long after the last one.
        let largest = 2 * self.chunk_size(size);
        let fits = |chunk: &StagingChunk| {
            let offset = chunk.offset.next_multiple_of(alignment);
            offset + size <= chunk.rb.size && chunk.rb.size <= largest
        };
        let has_room = |chunk: &StagingChunk| chunk.unsettled > 0 && fits(chunk);
        if let Some(index) = self.staging.iter().position(has_room) {
            return index;
        }

        // The smallest free chunk that fits. Of several that size it is the
        // one used last, so those that are no longer needed go unused and
        // are destroyed.
        let done = self.last_done(gpu);
        let free = self.staging.iter().enumerate();
        let free = free.filter(|&(_, chunk)| fits(chunk) && chunk.is_free(done));
        let best = free.min_by_key(|(_, chunk)| (chunk.rb.size, std::cmp::Reverse(chunk.used)));
        if let Some((index, _)) = best {
            return index;
        }

        let rb = self.make_chunk(size, gpu);
        self.staging.push(StagingChunk {
            rb,
            offset: 0,
            unsettled: 0,
            reader: 0,
            used: self.frames,
        });
        self.staging.len() - 1
    }

    /// The number of the last frame that the GPU is done with, as it is with
    /// every frame before that one.
    fn last_done(&mut self, gpu: &gpu::Context) -> u64 {
        let finished = self.unfinished.iter();
        let finished = finished.take_while(|sp| gpu.wait(sp, 0).is_over()).count();
        self.unfinished.drain(..finished);
        self.frames - self.unfinished.len() as u64
    }

    /// Olo: a frame that reads these pieces was submitted. They stay as they
    /// are until the GPU is done with it. This is also when free chunks are
    /// destroyed, if the belt holds over `KEPT_BYTES` and the last
    /// `UNUSED_FRAMES` frames had no use for them.
    pub fn submitted(
        &mut self,
        pieces: impl Iterator<Item = gpu::BufferPiece>,
        sp: &gpu::SyncPoint,
        gpu: &gpu::Context,
    ) {
        self.frames += 1;
        self.unfinished.push(sp.clone());
        for piece in pieces {
            self.settle(piece, Some(self.frames));
        }

        let (frames, done) = (self.frames, self.last_done(gpu));
        if self.held_bytes() > KEPT_BYTES {
            let unused = |chunk: &mut StagingChunk| {
                frames - chunk.used >= UNUSED_FRAMES && chunk.is_free(done)
            };
            for chunk in self.staging.extract_if(.., unused) {
                gpu.destroy_buffer(chunk.rb.raw);
            }
        }
    }

    /// Olo: no frame that was submitted reads this piece, and none will. Its
    /// chunk can be used again at once, unless something else in it is
    /// still needed.
    pub fn abandoned(&mut self, piece: gpu::BufferPiece) {
        self.settle(piece, None);
    }

    fn settle(&mut self, piece: gpu::BufferPiece, reader: Option<u64>) {
        let mut chunks = self.staging.iter_mut();
        let chunk = chunks.find(|chunk| chunk.unsettled > 0 && chunk.rb.raw == piece.buffer);
        debug_assert!(chunk.is_some(), "a piece settled twice, or not staged here");
        let Some(chunk) = chunk else { return };
        chunk.unsettled -= 1;
        chunk.used = self.frames;
        chunk.reader = reader.unwrap_or(chunk.reader);
        if chunk.unsettled == 0 {
            chunk.offset = 0;
        }
    }

    /// Olo: destroys every free staging chunk, however lately it was used. A
    /// chunk stays if a piece of it isn't settled, or if the GPU may still
    /// be reading it.
    pub fn trim_all(&mut self, gpu: &gpu::Context) {
        let done = self.last_done(gpu);
        for chunk in self.staging.extract_if(.., |chunk| chunk.is_free(done)) {
            gpu.destroy_buffer(chunk.rb.raw);
        }
    }

    /// Olo: the bytes of all the chunks this belt holds, those in use and
    /// those kept for later. It is what the belt takes of the GPU's memory.
    pub fn held_bytes(&self) -> u64 {
        let kept = self.buffers.iter().map(|(rb, _)| rb.size);
        let in_use = self.active.iter().map(|(rb, _)| rb.size);
        let staging = self.staging.iter().map(|chunk| chunk.rb.size);
        kept.chain(in_use).chain(staging).sum()
    }
}
