# Kernel heap

This chapter describes the allocator for the kernel's own data. The number of threads, open files and devices is not known when the kernel is built, so their data cannot have a fixed place in the kernel image. A *heap* hands out memory for it while the kernel runs. The code is in `ferux-core/src/heap.rs`.

The heap is the *global allocator* of the kernel: Rust's `alloc` library asks it for memory. So the kernel can use types such as `Box`, `Vec`, `String` and `BTreeMap`:

```rust,ignore
extern crate alloc;

use alloc::vec::Vec;

let mut squares = Vec::new();
for n in 0..100u64 {
    squares.push(n * n);
}
```

The `unsafe` code for this is all in `ferux-core`. Code in the kernel crate only needs the types, so that crate still contains no `unsafe`. Today, the trusted core allocates for [threads](threads.md): their table, and the record, the closure and the place for the result of each one. Except for its test kernels, the kernel crate itself does not allocate yet.

The heap needs no setup of its own. Before `frames::init`, every request is refused as out of memory. Between `frames::init` and `paging::init`, only requests for up to 4096 bytes work.

## Blocks

A request for up to 4096 bytes gets a *block*. Block sizes are powers of two, and a request gets the smallest block that it fits in. Each size is a *class*:

| Block size in bytes | Blocks in one frame |
|---:|---:|
| 8 | 512 |
| 16 | 256 |
| 32 | 128 |
| 64 | 64 |
| 128 | 32 |
| 256 | 16 |
| 512 | 8 |
| 1024 | 4 |
| 2048 | 2 |
| 4096 | 1 |

Each class has a list of its free blocks. Allocating takes the first block of the list, and freeing puts the block back at the start. Neither has to search, so the time does not depend on how many blocks there are.

When the list is empty, the heap takes one [frame](memory.md#the-frame-allocator) and splits it into blocks of that size. The frame has no header, so its blocks fill it completely. The list needs no memory of its own either: a free block holds the address of the next free block in its first 8 bytes. That is why the smallest block has 8 bytes.

A request may leave part of its block unused. Above 8 bytes, the worst size is one byte more than a block size, which leaves almost half of the block unused: a request for 1025 bytes gets a block of 2048. If all sizes between two block sizes are equally likely, it is about a quarter. A request below 8 bytes still gets 8, and a request with an alignment larger than its size gets a block as large as the alignment, so these can leave more unused.

### Alignment

A frame starts at a multiple of 4096, and its size is a multiple of every block size. So a block always starts at a multiple of its own size. If the alignment of a request is larger than its size, it gets a block of the size of the alignment.

An alignment above 4096 is refused as out of memory.

## Large requests

A request for more than 4096 bytes gets pages of [kernel memory](memory.md#kernel-memory), as many as it needs. They are in a row for the kernel, but the physical frames behind them may be anywhere. When the request is freed, its pages are unmapped and the frames go back to the frame allocator. After that, an access to them causes a page fault, until a later request gets the same addresses.

All large requests share the [range for kernel memory](memory.md#the-range), which has 1 GiB of addresses. The heap refuses a request that does not fit in a free part of it, also when there is enough memory.

There is an unmapped guard page before and after the pages. So an access past the end of the last page causes a page fault too. The heap cannot see an access past the requested size that is still in the last page.

## Changing the size

A list that grows asks the heap for a larger size. If the new size fits in the same block, or in the same number of pages, the memory stays where it is. Otherwise the heap allocates new memory, copies the contents and frees the old memory. If there is no new memory, the old memory stays valid and unchanged.

A smaller size can need new memory too, because the data moves to a smaller block or to fewer pages. So methods such as `Vec::shrink_to_fit` and `Vec::into_boxed_slice` can also run out of memory.

## Running out of memory

When a request needs new memory and there is not enough, the heap returns an error, and everything that is allocated stays as it was. If a large request fails halfway, page tables that were added for it stay, and later requests use them. A free block of another size does not help, because blocks never change their size. What happens then depends on the code that asked:

- Methods such as `Vec::try_reserve` return the error, so the caller can handle it. Code that allocates an amount that a user or a device decides should use them.
- Other methods, such as `Box::new` and `Vec::push`, have no way to report it. They end in a [panic report](panics.md) with this message:

```text
KERNEL PANIC: memory allocation of 1024 bytes failed
```

The report itself does not allocate, so it also works when no memory is left. Its location is in Rust's library, not in the code that asked.

## Rules for code that allocates

- **Not in interrupt handlers.** The handler of a device interrupt, such as the tick function of the timer, must not allocate or free memory. An attempt panics with `the heap was used in an interrupt handler`, in release builds too. Interrupts are off in a handler, so it has to be short, and getting new memory takes long. A handler that has to pass on data uses a buffer of a fixed size, as the [keyboard](keyboard.md) driver does.
- **Not in exception handlers.** An exception can stop the code that holds the lock of the heap. Its handler would then wait for that lock forever. Nothing checks this rule. Today it only concerns the breakpoint function, because all other exceptions end in a panic report.
- **Not in a panic report.** Taking a lock during a report halts the CPU core, so the report would stop at that point.
- **Not in the frame allocator or the page tables.** The heap gets its own memory from them, so it would call itself without end.
- **Allocating with a lock held is allowed.** Interrupts stay off for all of that time, so it is better to allocate first and then take the lock. There is one exception: the function that `paging::for_each_page` calls must not use the heap. The page tables are locked while it runs, so taking or giving back the pages of a large request would wait forever.
- **Use `try_reserve` when the amount comes from outside**, as described above.

The code that runs the handlers of device interrupts counts them: the count goes up before a handler and down after it. The heap checks it on every request. Whether interrupts are off would not be enough to tell, because they are also off while a lock is held.

## How much memory the heap uses

`ferux_core::heap::usage()` returns two numbers, in bytes:

| Field | Meaning |
|---|---|
| `used` | The blocks and pages in use now. They count with their full size. |
| `taken` | The memory that the heap has taken, which includes free blocks. |

The heap keeps the frames that it took for blocks, even when all blocks in them are free. They stay in the same class. So the memory for blocks never shrinks, and memory that was used for blocks of one size cannot be used for another size later. Pages for large requests are given back, and `taken` goes down again. Page tables for them are not counted.

## Checks

- The heap panics if a block is freed twice in a row. Otherwise it would hand out the same memory twice. It finds this only if no other block of the same class was freed or allocated in between. Safe code cannot free a block twice, so this check looks for mistakes in the trusted core.
- With the feature `heap-fill`, the heap fills each freed block with the byte `0xdd`. All test kernels enable it. Nothing checks these bytes later. Code that still uses the block then finds values that stand out, such as the address `0xdddddddddddddddd`. The first 8 bytes hold the address of the next free block.

## Locks

One lock protects the heap. It is not held while the heap takes a frame, or takes or gives back pages, because this takes longer. So interrupts are not off during that time, and the lock is never held together with those of [kernel memory](memory.md#giving-memory-back) and the frame allocator. The longest work with the lock held is splitting a frame into 512 blocks, or filling a block of 4096 bytes in a test kernel.

## Not supported yet

- Free frames in the heap are not given back to the frame allocator.
- All CPU cores will share one lock. Ferux runs on one core for now.
- Alignments above 4096 are refused.

## Testing

The unit tests use ordinary memory in place of frames. They cover every block size and every alignment, large requests, requests that change their size, running out of memory at every step, a block that is freed twice, and the counters. One test makes about 20,000 requests in an order that looks random but is the same in every run. It checks that no two requests share memory and that none loses its contents. Another test allocates and frees from four threads. One more test checks that every request in an interrupt handler panics and changes nothing. All of them also run [under Miri](testing.md#unit-tests-under-miri), two of them with fewer rounds. One of them needs Miri: it checks that the heap never relies on what the pointer of its caller may access.

| Test kernel | Checks |
|---|---|
| `heap` | Nothing can be allocated before there are frames, and nothing large before the switch of the page tables. A small value from before the switch is still there after it. `Box`, `String`, `BTreeMap` and `Vec` keep their contents. One list grows from a small block to many pages, and goes back to a block. Large requests are not executable and have guard pages. A list that still fits in its pages stays where it is. After the first round, repeated use takes no more memory. A size that is too large and an alignment above a frame are errors. The heap works after a timer interrupt. When all memory is used up, the code gets an error, every block keeps its contents, and freed blocks can be used again. |
| `heap_out_of_memory` | Code that does not handle a failed allocation gets a panic report with the size. |
| `heap_interrupt` | A tick function that allocates causes a panic report that says so. |
