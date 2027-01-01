# Program files

This chapter describes which program files Ferux accepts, and how it checks them. The code is `Program::parse` in `kernel/src/elf.rs`.

The kernel does not load programs yet, so only the unit tests use this part.

## The format

A program is an ELF file. The Rust compiler writes this format, and debuggers and other tools can read it. An ELF file starts with a header of 64 bytes. It says what kind of file this is, where the program starts, and where the list of *program headers* is. Each program header describes one part of the file:

- where its bytes are in the file, and how many there are
- the address where it goes in memory, and its size there
- whether the program may read it, write to it, or run it as code

`Program::parse` checks the file and returns a `Program`. This has the start address and the list of parts. Each part has its address, its size in memory, its bytes from the file, its rights, and the pages that it needs. If a part is larger in memory than in the file, the rest of it is zeros. Variables that start with 0 take no space in the file this way.

## The checks

A program file can be damaged, or made to attack the kernel. So every number in it can have any value:

- Nothing panics because of the file. Each problem is an error with its reason.
- No calculation can wrap around.
- No memory is allocated. A file can have at most 64 program headers and 16 parts, so the work for one file has a limit too.
- The code is in the `kernel` crate and uses no `unsafe`.

A file that needs something that Ferux does not have is refused at once. Otherwise the program would start and fail later, in a way that is hard to understand.

### The file

| A program file must | Error |
|---|---|
| start with the four bytes `7F 45 4C 46` | `NotElf` |
| have a complete header | `HeaderCutOff` |
| be for 64-bit CPUs, with the lowest byte of a number first | `Not64Bit`, `NotLittleEndian` |
| have version 1 of the format | `UnknownVersion` |
| not be made for another operating system. Files from the Rust compiler for `x86_64-unknown-none` have system 0. | `OtherSystem` |
| be for x86-64 | `OtherMachine` |
| be a program with a [fixed address](#a-fixed-address) | `Movable`, `NotAProgram` |
| have no flags for the CPU, because none are defined for x86-64 | `UnknownFileFlags` |
| have headers with the right size | `WrongHeaderSize` |
| have at most 64 program headers, all of them in the file | `TooManyHeaders`, `ProgramHeadersCutOff` |
| have at least 1 and at most 16 parts | `NoParts`, `TooManyParts` |
| start in the code of an executable part, and not in the zeros after it | `StartOutsideCode` |

Ferux does not read the section headers. Only linkers and debuggers need them.

### The parts

| A part must | Error |
|---|---|
| have all its bytes in the file | `PartCutOff` |
| not be larger in the file than in memory | `MoreInFileThanInMemory` |
| have an alignment that is a power of two, and an address that fits its position in the file | `WrongAlignment` |
| not be both writable and executable | `WritableAndExecutable` |
| be readable. The page tables of x86-64 cannot forbid only reading. | `NotReadable` |
| have no other flags | `UnknownPartFlags` |
| be in the [range for programs](memory.md#memory-of-programs), with all its pages | `OutsideRange` |
| have a higher address than the part before it | `WrongOrder` |
| not start in a page of the part before it, because a page has only one kind of rights | `SharedPage` |

A part with a size of 0 is left out, whatever its other fields say.

The size of a part in memory has no limit except the range for programs. A small file can ask for a part of many terabytes. So a loader must expect that the memory is not enough.

### Other program headers

| Program header | Meaning | What Ferux does |
|---|---|---|
| `PT_INTERP` | Another program loads this one. | Error `NeedsInterpreter` |
| `PT_DYNAMIC` | The program needs shared libraries, or its addresses must be changed. | Error `NeedsDynamicLinking` |
| `PT_TLS` | The program has thread-local variables. | Error `NeedsThreadLocals` |
| `PT_GNU_STACK` | Says whether the program runs code on its stack. | Error `ExecutableStack` if it does |
| `PT_GNU_RELRO` | A loader may make this memory read-only after it has changed the addresses in it. | Nothing. The memory stays writable for the program. |
| All others, for example for debuggers | | Nothing |

### A fixed address

The addresses in a program are chosen when it is built. A program that can run at any address needs a loader that changes the addresses in it, or code that does this at its start. Ferux has neither, so it accepts only programs with a fixed address. Two programs can use the same addresses, because each one has an [address space](memory.md#memory-of-programs) of its own.

The Rust compiler makes movable programs for `x86_64-unknown-none`, unless it gets the option `-C relocation-model=static`.

## Testing

The unit tests use a file with the program headers that the Rust compiler and its linker wrote for a small program. They check:

- each wrong field in the ELF header, and each rule for a part, also at its limits
- the file cut off at every length
- 50,000 files with random changes, and 20,000 files with random parts. The random numbers are the same in every run. None may cause a panic, and each file that is accepted must keep all rules.
