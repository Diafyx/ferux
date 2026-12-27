# Kernel heap

This chapter describes the allocator for the kernel's own data. The number of threads, open files and devices is not known when the kernel is built, so their data cannot have a fixed place in the kernel image. A *heap* hands out memory for it while the kernel runs. The code is in `ferux-core/src/heap.rs`.

The kernel does not use the heap yet. The unit tests do.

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

A request for more than 4096 bytes gets pages of its own, as many as it needs. They are in a row for the kernel, but the physical frames behind them may be anywhere. When the request is freed, its pages are given back.

## Changing the size

A list that grows asks the heap for a larger size. If the new size fits in the same block, or in the same number of pages, the memory stays where it is. Otherwise the heap allocates new memory, copies the contents and frees the old memory. If there is no new memory, the old memory stays valid and unchanged.

A smaller size can need new memory too, because the data moves to a smaller block or to fewer pages. So methods such as `Vec::shrink_to_fit` and `Vec::into_boxed_slice` can also run out of memory.

## Running out of memory

When a request needs new memory and there is not enough, the heap returns an error and changes nothing. A free block of another size does not help, because blocks never change their size.

## How much memory the heap uses

The heap counts two numbers, in bytes:

| Number | Meaning |
|---|---|
| `used` | The blocks and pages in use now. They count with their full size. |
| `taken` | The memory that the heap has taken, which includes free blocks. |

The heap keeps the frames that it took for blocks, even when all blocks in them are free. They stay in the same class. So the memory for blocks never shrinks, and memory that was used for blocks of one size cannot be used for another size later. Pages for large requests are given back, and `taken` goes down again.

## Checks

- The heap panics if a block is freed twice in a row. Otherwise it would hand out the same memory twice. It finds this only if no other block of the same class was freed or allocated in between. Safe code cannot free a block twice, so this check looks for mistakes in the trusted core.
- The heap can fill each freed block with the byte `0xdd`. Nothing checks these bytes later. Code that still uses the block then finds values that stand out, such as the address `0xdddddddddddddddd`. The first 8 bytes hold the address of the next free block.

## Locks

One lock protects the heap. It is not held while the heap takes a frame, or takes or gives back pages, because this takes longer. So interrupts are not off during that time.

## Not supported yet

- Free frames in the heap are not given back to the frame allocator.
- All CPU cores will share one lock. Ferux runs on one core for now.
- Alignments above 4096 are refused.

## Testing

The unit tests use ordinary memory in place of frames. They cover every block size and every alignment, large requests, requests that change their size, running out of memory at every step, a block that is freed twice, and the counters. One test makes about 20,000 requests in an order that looks random but is the same in every run. It checks that no two requests share memory and that none loses its contents. Another test allocates and frees from four threads. All of them also run [under Miri](testing.md#unit-tests-under-miri), two of them with fewer rounds. One of them needs Miri: it checks that the heap never relies on what the pointer of its caller may access.
