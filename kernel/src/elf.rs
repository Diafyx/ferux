//! Reads program files.
//!
//! A program for Ferux is a 64-bit x86 ELF file, the format that the Rust compiler
//! writes. The file starts with a header, which leads to a list of *program headers*.
//! They say which parts of the file go to which address in memory, and what the program
//! may do there. [`Program::parse`] checks all of this. It loads nothing.
//!
//! Every byte of the file can be wrong, by mistake or on purpose. So nothing here panics
//! because of the file, and nothing is allocated. Ferux refuses what it does not support,
//! because a program that runs without it would fail later in a way that is hard to
//! understand.
//!
//! The rules come from the ELF specification ("System V Application Binary Interface",
//! chapters "ELF Header" and "Program Header") and its supplement for x86-64.

use core::fmt;
use core::ops::Range;

use ferux_core::paging::PAGE_SIZE;

/// The most parts that a program can have. The linker makes 4.
pub const MAX_PARTS: usize = 16;

/// The most program headers that a file can have, also of kinds that Ferux ignores. This
/// limits the work for one file.
const MAX_HEADERS: u16 = 64;

/// The first four bytes of every ELF file.
const MAGIC: &[u8; 4] = b"\x7fELF";
/// The size of the ELF header.
const HEADER_SIZE: u16 = 64;
/// The size of one program header.
const PROGRAM_HEADER_SIZE: u16 = 56;

/// The only version of the format.
const VERSION: u8 = 1;
const CLASS_64_BIT: u8 = 2;
const LITTLE_ENDIAN: u8 = 1;
const MACHINE_X86_64: u16 = 62;

/// The type of a program with a fixed address.
const TYPE_FIXED: u16 = 2;
/// The type of a program that can run at any address, and of a shared library.
const TYPE_MOVABLE: u16 = 3;

/// The kinds of program headers that matter to Ferux. A loader may ignore all others, for
/// example those for debuggers.
const PT_LOAD: u32 = 1;
const PT_DYNAMIC: u32 = 2;
const PT_INTERP: u32 = 3;
const PT_TLS: u32 = 7;
const PT_GNU_STACK: u32 = 0x6474_e551;

/// The flags of a part.
const EXECUTE: u32 = 1;
const WRITE: u32 = 2;
const READ: u32 = 4;

/// Why Ferux does not accept a program file.
///
/// The errors about one part have its address in memory, as the file gives it.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Error {
    /// The file does not start with the four bytes of an ELF file.
    NotElf,
    /// The file ends inside the ELF header.
    HeaderCutOff,
    /// The program is not for 64-bit CPUs.
    Not64Bit,
    /// Numbers in the file have their highest byte first.
    NotLittleEndian,
    /// The file has an unknown version of the ELF format.
    UnknownVersion,
    /// The program is for another operating system. The value is its number.
    OtherSystem(u8),
    /// The program is for another kind of CPU. The value is its number.
    OtherMachine(u16),
    /// The program can run at any address, or the file is a shared library.
    Movable,
    /// The file is not a program. The value is its type.
    NotAProgram(u16),
    /// The file has flags for the CPU. The x86-64 supplement has none.
    UnknownFileFlags(u32),
    /// The ELF header or the program headers do not have the size that they must have.
    WrongHeaderSize(u16),
    /// There are more than 64 program headers.
    TooManyHeaders(u16),
    /// The program headers are not completely in the file.
    ProgramHeadersCutOff,
    /// The program needs another program that loads it.
    NeedsInterpreter,
    /// The program needs shared libraries, or changes to its addresses.
    NeedsDynamicLinking,
    /// The program has thread-local variables.
    NeedsThreadLocals,
    /// The program wants to run code on its stack.
    ExecutableStack,
    /// There are more than [`MAX_PARTS`] parts.
    TooManyParts,
    /// No part goes to memory.
    NoParts,
    /// The contents of the part are not completely in the file.
    PartCutOff(u64),
    /// The part has more bytes in the file than in memory.
    MoreInFileThanInMemory(u64),
    /// The alignment is not a power of two, or the position in the file and the address
    /// do not match it.
    WrongAlignment(u64),
    /// The part is both writable and executable.
    WritableAndExecutable(u64),
    /// The program may not read the part. x86-64 pages cannot forbid that alone.
    NotReadable(u64),
    /// The part has flags that Ferux does not know.
    UnknownPartFlags(u64),
    /// The part is not completely in the range for programs.
    OutsideRange(u64),
    /// The part has a lower address than the one before it.
    WrongOrder(u64),
    /// The part starts in a page of the one before it.
    SharedPage(u64),
    /// The program does not start in the code from the file. The value is the address of
    /// its first instruction.
    StartOutsideCode(u64),
}

impl fmt::Display for Error {
    /// Writes the reason, without a line break or a full stop at the end.
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::NotElf => write!(f, "not an ELF file"),
            Self::HeaderCutOff => write!(f, "the file ends inside the ELF header"),
            Self::Not64Bit => write!(f, "not a 64-bit program"),
            Self::NotLittleEndian => write!(f, "not a little-endian program"),
            Self::UnknownVersion => write!(f, "unknown version of the ELF format"),
            Self::OtherSystem(system) => write!(f, "for another operating system ({system})"),
            Self::OtherMachine(machine) => write!(f, "for another kind of CPU ({machine})"),
            Self::Movable => write!(f, "a program without a fixed address, or a library"),
            Self::NotAProgram(kind) => write!(f, "an ELF file of type {kind}, not a program"),
            Self::UnknownFileFlags(flags) => write!(f, "unknown flags {flags:#x}"),
            Self::WrongHeaderSize(size) => write!(f, "a header with {size} bytes"),
            Self::TooManyHeaders(count) => {
                write!(
                    f,
                    "{count} program headers, at most {MAX_HEADERS} are allowed"
                )
            }
            Self::ProgramHeadersCutOff => write!(f, "the program headers are not in the file"),
            Self::NeedsInterpreter => write!(f, "needs another program that loads it"),
            Self::NeedsDynamicLinking => write!(f, "needs dynamic linking"),
            Self::NeedsThreadLocals => write!(f, "has thread-local variables"),
            Self::ExecutableStack => write!(f, "wants an executable stack"),
            Self::TooManyParts => write!(f, "more than {MAX_PARTS} parts"),
            Self::NoParts => write!(f, "nothing to load"),
            Self::PartCutOff(at) => write!(f, "the part at {at:#x} is not in the file"),
            Self::MoreInFileThanInMemory(at) => {
                write!(
                    f,
                    "the part at {at:#x} is larger in the file than in memory"
                )
            }
            Self::WrongAlignment(at) => write!(f, "the part at {at:#x} is not aligned"),
            Self::WritableAndExecutable(at) => {
                write!(f, "the part at {at:#x} is writable and executable")
            }
            Self::NotReadable(at) => write!(f, "the part at {at:#x} is not readable"),
            Self::UnknownPartFlags(at) => write!(f, "the part at {at:#x} has unknown flags"),
            Self::OutsideRange(at) => {
                write!(f, "the part at {at:#x} is outside the range for programs")
            }
            Self::WrongOrder(at) => write!(f, "the part at {at:#x} is not in order"),
            Self::SharedPage(at) => {
                write!(f, "the part at {at:#x} shares a page with the one before")
            }
            Self::StartOutsideCode(at) => write!(f, "the start address {at:#x} is not in code"),
        }
    }
}

/// What a program may do with a part of its memory.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Rights {
    /// Read, for constants.
    Read,
    /// Read and write, for variables.
    ReadWrite,
    /// Read and run, for code.
    ReadExecute,
}

/// A part of a program that goes to memory.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Part<'a> {
    /// Where the part starts in memory. This need not be the start of a page.
    pub address: u64,
    /// The size in memory, in bytes. It is at least 1, and not less than `data`.
    pub size: u64,
    /// The contents from the file. The rest of the part is zeros.
    pub data: &'a [u8],
    pub rights: Rights,
    /// The pages that the part needs, from the start of the first one to the end of the
    /// last one. No other part of the program has one of them.
    pub pages: Range<u64>,
}

/// A program file that passed all checks.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Program<'a> {
    start: u64,
    /// The parts, from the lowest address up. The empty places are at the end.
    parts: [Option<Part<'a>>; MAX_PARTS],
}

impl<'a> Program<'a> {
    /// Checks a program file, and finds the parts that go to memory.
    ///
    /// Every page of the program must be in `allowed`, the range of addresses that
    /// programs may use.
    ///
    /// The size of a part in memory comes from the file and has no other limit. So the
    /// caller must expect a program that needs more memory than there is.
    pub fn parse(file: &'a [u8], allowed: &Range<u64>) -> Result<Self, Error> {
        let header = Header::parse(file)?;
        let mut parts = [const { None }; MAX_PARTS];
        let mut last: Option<&Part<'_>> = None;
        let mut free = parts.iter_mut();
        for header in header.program_headers(file)? {
            let header = ProgramHeader::read(header).ok_or(Error::ProgramHeadersCutOff)?;
            match header.kind {
                PT_LOAD => {}
                PT_INTERP => return Err(Error::NeedsInterpreter),
                PT_DYNAMIC => return Err(Error::NeedsDynamicLinking),
                PT_TLS => return Err(Error::NeedsThreadLocals),
                PT_GNU_STACK if header.flags & EXECUTE != 0 => return Err(Error::ExecutableStack),
                _ => continue,
            }
            let Some(part) = header.part(file, allowed)? else {
                continue;
            };
            if let Some(last) = last {
                // The specification asks for this order.
                if part.address < last.address {
                    return Err(Error::WrongOrder(part.address));
                }
                if part.pages.start < last.pages.end {
                    return Err(Error::SharedPage(part.address));
                }
            }
            last = Some(free.next().ok_or(Error::TooManyParts)?.insert(part));
        }
        if last.is_none() {
            return Err(Error::NoParts);
        }
        let program = Self {
            start: header.start,
            parts,
        };
        if !program.parts().any(|part| part.has_code_at(header.start)) {
            return Err(Error::StartOutsideCode(header.start));
        }
        Ok(program)
    }

    /// The address of the first instruction. It is in the contents of an executable part.
    pub fn start(&self) -> u64 {
        self.start
    }

    /// The parts that go to memory, from the lowest address up. There is at least one.
    pub fn parts(&self) -> impl Iterator<Item = &Part<'a>> {
        self.parts.iter().flatten()
    }
}

impl Part<'_> {
    /// Whether the file has code for this address.
    fn has_code_at(&self, address: u64) -> bool {
        self.rights == Rights::ReadExecute
            && address
                .checked_sub(self.address)
                .is_some_and(|offset| offset < self.data.len() as u64)
    }
}

/// The fields of the ELF header that Ferux needs after the checks.
struct Header {
    start: u64,
    /// Where the program headers start in the file.
    table: u64,
    count: u16,
}

impl Header {
    /// Reads the ELF header, and checks that the file is a program for Ferux.
    fn parse(file: &[u8]) -> Result<Self, Error> {
        if !file.starts_with(MAGIC) {
            return Err(Error::NotElf);
        }
        let raw = RawHeader::read(file).ok_or(Error::HeaderCutOff)?;
        // The first four bytes are checked already. After these four comes the version of
        // the rules of the operating system, which has no meaning for system 0, and then
        // seven unused bytes.
        let [_, _, _, _, class, order, version, system, ..] = raw.identification;
        // These checks come first, because `class` and `order` say how to read the rest.
        if class != CLASS_64_BIT {
            return Err(Error::Not64Bit);
        }
        if order != LITTLE_ENDIAN {
            return Err(Error::NotLittleEndian);
        }
        if version != VERSION || raw.version != u32::from(VERSION) {
            return Err(Error::UnknownVersion);
        }
        if system != 0 {
            return Err(Error::OtherSystem(system));
        }
        if raw.machine != MACHINE_X86_64 {
            return Err(Error::OtherMachine(raw.machine));
        }
        // The only place that decides whether a program must have a fixed address. A
        // movable one also needs changes to its addresses, which `PT_DYNAMIC` lists.
        match raw.kind {
            TYPE_FIXED => {}
            TYPE_MOVABLE => return Err(Error::Movable),
            kind => return Err(Error::NotAProgram(kind)),
        }
        if raw.flags != 0 {
            return Err(Error::UnknownFileFlags(raw.flags));
        }
        if raw.header_size != HEADER_SIZE {
            return Err(Error::WrongHeaderSize(raw.header_size));
        }
        if raw.count != 0 && raw.program_header_size != PROGRAM_HEADER_SIZE {
            return Err(Error::WrongHeaderSize(raw.program_header_size));
        }
        // Also refuses 0xffff, which means that the real number is somewhere else.
        if raw.count > MAX_HEADERS {
            return Err(Error::TooManyHeaders(raw.count));
        }
        Ok(Self {
            start: raw.start,
            table: raw.table,
            count: raw.count,
        })
    }

    /// The bytes of each program header.
    fn program_headers<'a>(
        &self,
        file: &'a [u8],
    ) -> Result<impl Iterator<Item = &'a [u8]> + use<'a>, Error> {
        let size = u64::from(self.count) * u64::from(PROGRAM_HEADER_SIZE);
        let table = bytes_at(file, self.table, size).ok_or(Error::ProgramHeadersCutOff)?;
        Ok(table.chunks_exact(PROGRAM_HEADER_SIZE.into()))
    }
}

/// The ELF header as it is in the file, without the fields for section headers, which
/// only linkers and debuggers need.
struct RawHeader {
    identification: [u8; 16],
    kind: u16,
    machine: u16,
    version: u32,
    start: u64,
    table: u64,
    flags: u32,
    header_size: u16,
    program_header_size: u16,
    count: u16,
}

impl RawHeader {
    /// Reads the header. Returns `None` if the file ends before the header does.
    fn read(file: &[u8]) -> Option<Self> {
        let mut fields = Fields(file.get(..HEADER_SIZE.into())?);
        Some(Self {
            identification: fields.next()?,
            kind: fields.u16()?,
            machine: fields.u16()?,
            version: fields.u32()?,
            start: fields.u64()?,
            table: fields.u64()?,
            flags: {
                // The place of the section headers.
                fields.u64()?;
                fields.u32()?
            },
            header_size: fields.u16()?,
            program_header_size: fields.u16()?,
            count: fields.u16()?,
        })
    }
}

/// A program header as it is in the file.
struct ProgramHeader {
    kind: u32,
    flags: u32,
    offset: u64,
    address: u64,
    size_in_file: u64,
    size: u64,
    alignment: u64,
}

impl ProgramHeader {
    /// Reads a program header. Returns `None` if there are too few bytes.
    fn read(bytes: &[u8]) -> Option<Self> {
        let mut fields = Fields(bytes);
        Some(Self {
            kind: fields.u32()?,
            flags: fields.u32()?,
            offset: fields.u64()?,
            address: fields.u64()?,
            size_in_file: {
                // The physical address, which has no meaning for programs.
                fields.u64()?;
                fields.u64()?
            },
            size: fields.u64()?,
            alignment: fields.u64()?,
        })
    }

    /// Checks a part that goes to memory. Returns `None` if it is empty.
    fn part<'a>(&self, file: &'a [u8], allowed: &Range<u64>) -> Result<Option<Part<'a>>, Error> {
        let address = self.address;
        if self.size_in_file > self.size {
            return Err(Error::MoreInFileThanInMemory(address));
        }
        // There is nothing to load, so the other fields do not matter.
        if self.size == 0 {
            return Ok(None);
        }
        // 0 and 1 mean that every address is fine.
        if self.alignment > 1
            && !(self.alignment.is_power_of_two()
                && address % self.alignment == self.offset % self.alignment)
        {
            return Err(Error::WrongAlignment(address));
        }
        let rights = match self.flags {
            flags if flags & !(READ | WRITE | EXECUTE) != 0 => {
                return Err(Error::UnknownPartFlags(address));
            }
            flags if flags & WRITE != 0 && flags & EXECUTE != 0 => {
                return Err(Error::WritableAndExecutable(address));
            }
            flags if flags & READ == 0 => return Err(Error::NotReadable(address)),
            flags if flags & WRITE != 0 => Rights::ReadWrite,
            flags if flags & EXECUTE != 0 => Rights::ReadExecute,
            _ => Rights::Read,
        };
        let pages = pages(address, self.size)
            .filter(|pages| allowed.start <= pages.start && pages.end <= allowed.end)
            .ok_or(Error::OutsideRange(address))?;
        // The position in the file has no meaning if there is nothing in the file.
        let data = match self.size_in_file {
            0 => &[],
            size => bytes_at(file, self.offset, size).ok_or(Error::PartCutOff(address))?,
        };
        Ok(Some(Part {
            address,
            size: self.size,
            data,
            rights,
            pages,
        }))
    }
}

/// The pages with the `size` bytes from `address` on. Returns `None` if the addresses
/// wrap around.
fn pages(address: u64, size: u64) -> Option<Range<u64>> {
    let end = address
        .checked_add(size)?
        .checked_next_multiple_of(PAGE_SIZE)?;
    Some(address - address % PAGE_SIZE..end)
}

/// The `size` bytes of the file from `offset` on. Returns `None` if they are not all in
/// the file.
fn bytes_at(file: &[u8], offset: u64, size: u64) -> Option<&[u8]> {
    let start = usize::try_from(offset).ok()?;
    let size = usize::try_from(size).ok()?;
    file.get(start..)?.get(..size)
}

/// Reads the fields of a header one after the other. Each function returns `None` if
/// there are too few bytes left.
struct Fields<'a>(&'a [u8]);

impl Fields<'_> {
    fn next<const SIZE: usize>(&mut self) -> Option<[u8; SIZE]> {
        let (field, rest) = self.0.split_first_chunk()?;
        self.0 = rest;
        Some(*field)
    }

    fn u16(&mut self) -> Option<u16> {
        self.next().map(u16::from_le_bytes)
    }

    fn u32(&mut self) -> Option<u32> {
        self.next().map(u32::from_le_bytes)
    }

    fn u64(&mut self) -> Option<u64> {
        self.next().map(u64::from_le_bytes)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// The range for programs, as the chapter "Memory" describes it.
    const ALLOWED: Range<u64> = 0x1_0000..0x7fff_ffff_f000;

    /// The kinds of three program headers that Ferux ignores.
    const PT_PHDR: u32 = 6;
    const PT_GNU_EH_FRAME: u32 = 0x6474_e550;
    const PT_GNU_RELRO: u32 = 0x6474_e552;

    /// The kind, the flags, the offset, the address, the size in the file, the size in
    /// memory and the alignment.
    type Raw = (u32, u32, u64, u64, u64, u64, u64);

    /// The program headers that Rust 1.100.1 and its linker wrote for a small program with
    /// a fixed address.
    const REAL: [Raw; 8] = [
        (PT_PHDR, READ, 0x40, 0x20_0040, 0x1c0, 0x1c0, 8),
        (PT_LOAD, READ, 0, 0x20_0000, 0x384, 0x384, 0x1000),
        (
            PT_LOAD,
            READ | EXECUTE,
            0x390,
            0x20_1390,
            0xc82,
            0xc82,
            0x1000,
        ),
        (
            PT_LOAD,
            READ | WRITE,
            0x1018,
            0x20_3018,
            0x20,
            0xfe8,
            0x1000,
        ),
        (PT_LOAD, READ | WRITE, 0x1038, 0x20_4038, 8, 8, 0x1000),
        (PT_GNU_RELRO, READ, 0x1018, 0x20_3018, 0x20, 0xfe8, 1),
        (PT_GNU_EH_FRAME, READ, 0x358, 0x20_0358, 0xc, 0xc, 4),
        (PT_GNU_STACK, READ | WRITE, 0, 0, 0, 0, 0),
    ];
    /// The start address of the same program.
    const START: u64 = 0x20_13e0;
    /// The end of the last part in the file. Only section headers follow in a real file.
    const FILE_SIZE: usize = 0x1040;

    /// Where the fields are in the ELF header and in a program header.
    const KIND: usize = 16;
    const START_FIELD: usize = 24;
    const TABLE: usize = 32;
    const COUNT: usize = 56;

    /// Makes a file with these program headers. The bytes after them are all the same.
    fn file(headers: &[Raw]) -> Vec<u8> {
        let mut file = vec![0xcc; FILE_SIZE];
        let mut end = 0;
        let mut add = |bytes: &[u8]| {
            file[end..][..bytes.len()].copy_from_slice(bytes);
            end += bytes.len();
        };
        add(b"\x7fELF\x02\x01\x01\0\0\0\0\0\0\0\0\0");
        add(&2u16.to_le_bytes()); // type
        add(&62u16.to_le_bytes()); // machine
        add(&1u32.to_le_bytes()); // version
        add(&START.to_le_bytes());
        add(&64u64.to_le_bytes()); // program headers
        add(&0xad2d0u64.to_le_bytes()); // section headers
        add(&0u32.to_le_bytes()); // flags
        for field in [64, 56, headers.len() as u16, 64, 19, 17] {
            add(&field.to_le_bytes());
        }
        for &(kind, flags, offset, address, size_in_file, size, alignment) in headers {
            add(&kind.to_le_bytes());
            add(&flags.to_le_bytes());
            for field in [offset, address, address, size_in_file, size, alignment] {
                add(&field.to_le_bytes());
            }
        }
        file
    }

    fn parse(file: &[u8]) -> Result<Program<'_>, Error> {
        Program::parse(file, &ALLOWED)
    }

    /// The error for [`REAL`] after `change` has changed its headers.
    fn error(change: impl FnOnce(&mut Vec<Raw>)) -> Option<Error> {
        let mut headers = REAL.to_vec();
        change(&mut headers);
        parse(&file(&headers)).err()
    }

    #[test]
    fn a_file_from_the_rust_compiler_is_accepted() {
        let mut file = file(&REAL);
        // Each byte differs from its neighbors, so wrong bytes in a part are noticed.
        for (number, byte) in file[0x390..].iter_mut().enumerate() {
            *byte = number as u8;
        }
        let program = parse(&file).unwrap();
        assert_eq!(program.start(), START);
        let part = |address, size, data, rights, pages| Part {
            address,
            size,
            data,
            rights,
            pages,
        };
        let expected = [
            part(
                0x20_0000,
                0x384,
                &file[..0x384],
                Rights::Read,
                0x20_0000..0x20_1000,
            ),
            part(
                0x20_1390,
                0xc82,
                &file[0x390..0x1012],
                Rights::ReadExecute,
                0x20_1000..0x20_3000,
            ),
            part(
                0x20_3018,
                0xfe8,
                &file[0x1018..0x1038],
                Rights::ReadWrite,
                0x20_3000..0x20_4000,
            ),
            part(
                0x20_4038,
                8,
                &file[0x1038..0x1040],
                Rights::ReadWrite,
                0x20_4000..0x20_5000,
            ),
        ];
        assert!(program.parts().eq(&expected));
    }

    #[test]
    fn a_wrong_field_in_the_elf_header_is_refused() {
        // The offset of a byte, its value, and the error.
        let cases = [
            (0, 0, Error::NotElf),
            (3, b'G', Error::NotElf),
            (4, 1, Error::Not64Bit),
            (5, 2, Error::NotLittleEndian),
            (6, 0, Error::UnknownVersion),
            (7, 3, Error::OtherSystem(3)),
            (KIND, 0, Error::NotAProgram(0)),
            (KIND, 1, Error::NotAProgram(1)),
            (KIND, 3, Error::Movable),
            (KIND, 4, Error::NotAProgram(4)),
            (KIND + 1, 0xfe, Error::NotAProgram(0xfe02)),
            (18, 183, Error::OtherMachine(183)),
            (19, 1, Error::OtherMachine(0x13e)),
            (20, 2, Error::UnknownVersion),
            (23, 1, Error::UnknownVersion),
            (48, 1, Error::UnknownFileFlags(1)),
            (51, 0x80, Error::UnknownFileFlags(0x8000_0000)),
            (52, 52, Error::WrongHeaderSize(52)),
            (54, 32, Error::WrongHeaderSize(32)),
            (54, 0, Error::WrongHeaderSize(0)),
            (COUNT, 65, Error::TooManyHeaders(65)),
            (COUNT + 1, 1, Error::TooManyHeaders(0x108)),
            (COUNT, 0, Error::NoParts),
            // The table would be behind the end of the file, or its end wraps around.
            (TABLE + 2, 1, Error::ProgramHeadersCutOff),
            (TABLE + 7, 0xff, Error::ProgramHeadersCutOff),
            (START_FIELD, 0, Error::StartOutsideCode(START & !0xff)),
        ];
        for (offset, value, expected) in cases {
            let mut file = file(&REAL);
            // The start of the code is not on a round address.
            if offset == START_FIELD {
                file[START_FIELD + 1] = 0x13;
            }
            assert_ne!(file[offset], value);
            file[offset] = value;
            assert_eq!(parse(&file).err(), Some(expected), "byte {offset}: {value}");
        }
        // These bytes have no meaning for a loader: the version of the rules of the
        // system, the padding, and the fields for section headers.
        for offset in (8..16).chain(40..48).chain(58..64) {
            let mut file = file(&REAL);
            file[offset] ^= 0xff;
            assert_eq!(parse(&file).err(), None, "byte {offset}");
        }
    }

    #[test]
    fn a_file_that_is_cut_off_is_refused() {
        let file = file(&REAL);
        let headers = 64 + REAL.len() * 56;
        for length in 0..file.len() {
            // Miri is slow, so it gets only some of the lengths.
            if cfg!(miri) && length % 37 != 0 {
                continue;
            }
            let expected = match length {
                0..4 => Error::NotElf,
                4..64 => Error::HeaderCutOff,
                _ if length < headers => Error::ProgramHeadersCutOff,
                _ if length < 0x384 => Error::PartCutOff(0x20_0000),
                _ if length < 0x1012 => Error::PartCutOff(0x20_1390),
                _ if length < 0x1038 => Error::PartCutOff(0x20_3018),
                _ => Error::PartCutOff(0x20_4038),
            };
            assert_eq!(parse(&file[..length]).err(), Some(expected), "{length}");
        }
    }

    #[test]
    fn what_ferux_does_not_support_is_refused() {
        for (kind, expected) in [
            (PT_INTERP, Error::NeedsInterpreter),
            (PT_DYNAMIC, Error::NeedsDynamicLinking),
            (PT_TLS, Error::NeedsThreadLocals),
        ] {
            // At the start and at the end of the list.
            assert_eq!(error(|h| h[0].0 = kind), Some(expected));
            assert_eq!(error(|h| h[7].0 = kind), Some(expected));
        }
        assert_eq!(error(|h| h[7].1 |= EXECUTE), Some(Error::ExecutableStack));
        // Without this header, the program says nothing about its stack.
        assert_eq!(error(|h| h.truncate(7)), None);
        // Other kinds are ignored.
        assert_eq!(error(|h| h[0].0 = 0x6fff_ffff), None);
    }

    #[test]
    fn only_three_kinds_of_rights_are_allowed() {
        // The last part, because the code must stay executable.
        for flags in 0..8 {
            let expected = match flags {
                4..=6 => None,
                3 | 7 => Some(Error::WritableAndExecutable(0x20_4038)),
                _ => Some(Error::NotReadable(0x20_4038)),
            };
            assert_eq!(error(|h| h[4].1 = flags), expected, "{flags}");
        }
        for bit in 3..32 {
            let expected = Some(Error::UnknownPartFlags(0x20_4038));
            assert_eq!(error(|h| h[4].1 |= 1 << bit), expected, "{bit}");
        }
    }

    #[test]
    fn the_contents_of_a_part_must_be_in_the_file_and_fit() {
        let too_large = Some(Error::MoreInFileThanInMemory(0x20_4038));
        assert_eq!(error(|h| h[4].4 = 9), too_large);
        assert_eq!(error(|h| h[4].5 = 7), too_large);
        assert_eq!(error(|h| h[4].5 = 0), too_large);
        let cut_off = Some(Error::PartCutOff(0x20_4038));
        // One page further, so that the alignment is right.
        assert_eq!(error(|h| h[4].2 += PAGE_SIZE), cut_off);
        // The end in the file wraps around.
        assert_eq!(error(|h| h[4].2 = 0xffff_ffff_ffff_f038), cut_off);
        assert_eq!(
            error(|h| (h[4].4, h[4].5) = (0x1000_0000_0000, 0x1000_0000_0000)),
            cut_off
        );
        // A part with only zeros has nothing in the file, so its position does not matter.
        assert_eq!(error(|h| (h[4].2, h[4].4) = (0xffff_f038, 0)), None);
    }

    #[test]
    fn an_empty_part_is_left_out() {
        let mut headers = REAL.to_vec();
        // Every other field would be wrong.
        headers.insert(2, (PT_LOAD, 0xffff_ffff, u64::MAX, u64::MAX, 0, 0, 3));
        assert_eq!(parse(&file(&headers)).unwrap().parts().count(), 4);
        assert_eq!(
            parse(&file(&[(PT_LOAD, READ, 0, 0, 0, 0, 0)])).err(),
            Some(Error::NoParts)
        );
        // Then its contents have no place in memory.
        let not_empty = (PT_LOAD, READ, 0, 0, 1, 0, 0);
        assert_eq!(
            error(|h| h.insert(1, not_empty)),
            Some(Error::MoreInFileThanInMemory(0))
        );
    }

    #[test]
    fn the_alignment_must_match() {
        let wrong = Some(Error::WrongAlignment(0x20_4038));
        assert_eq!(error(|h| h[4].6 = 3), wrong);
        assert_eq!(error(|h| h[4].6 = 0x1001), wrong);
        assert_eq!(error(|h| h[4].6 = u64::MAX), wrong);
        assert_eq!(error(|h| h[4].2 += 1), wrong);
        // 0x1038 and 0x20_4038 have the same rest up to 0x1000, and not from 0x2000 on.
        for shift in 0..64 {
            let expected = if shift <= 12 { None } else { wrong };
            assert_eq!(error(|h| h[4].6 = 1 << shift), expected, "{shift}");
        }
        // Every address is fine.
        assert_eq!(error(|h| (h[4].2, h[4].4, h[4].6) = (1, 8, 0)), None);
        assert_eq!(error(|h| (h[4].2, h[4].4, h[4].6) = (1, 8, 1)), None);
    }

    #[test]
    fn every_page_must_be_in_the_range_for_programs() {
        // A program with one part, and its start address.
        let result = |address: u64, size: u64| {
            let code = (PT_LOAD, READ | EXECUTE, 0, address, 1, size, 0);
            let mut file = file(&[code]);
            file[START_FIELD..][..8].copy_from_slice(&address.to_le_bytes());
            parse(&file).err()
        };
        let (start, end) = (ALLOWED.start, ALLOWED.end);
        for (address, size) in [
            (start, 1),
            (start + 1, PAGE_SIZE),
            (end - PAGE_SIZE, PAGE_SIZE),
            (end - 1, 1),
            (start, end - start),
        ] {
            assert_eq!(result(address, size), None, "{address:#x}, {size:#x}");
        }
        for (address, size) in [
            (0, 1),
            (start - 1, 1),
            (start - 1, 2),
            (end - 1, 2),
            (end, 1),
            (start, end - start + 1),
            (0x8000_0000_0000, 1),
            (0xffff_ffff_8000_0000, 1),
            // The end wraps around, before or after it is rounded up.
            (start, u64::MAX),
            (u64::MAX, 1),
            (u64::MAX - 1, 1),
            (u64::MAX, u64::MAX),
        ] {
            let expected = Some(Error::OutsideRange(address));
            assert_eq!(result(address, size), expected, "{address:#x}, {size:#x}");
        }
        // Another range, also one that does not start at a page.
        let file = file(&REAL);
        let outside = |at| Some(Error::OutsideRange(at));
        let parse = |allowed| Program::parse(&file, &allowed).err();
        assert_eq!(parse(0x20_0000..0x20_5000), None);
        assert_eq!(parse(0x20_0001..0x20_5000), outside(0x20_0000));
        assert_eq!(parse(0x20_0000..0x20_4fff), outside(0x20_4038));
        assert_eq!(parse(0..0), outside(0x20_0000));
    }

    #[test]
    fn parts_must_be_in_order_and_have_their_own_pages() {
        // The third part ends exactly at the start of the page of the fourth one.
        assert_eq!(REAL[3].3 + REAL[3].5, 0x20_4000);
        assert_eq!(error(|h| h[3].5 += 1), Some(Error::SharedPage(0x20_4038)));
        assert_eq!(
            error(|h| h[4].3 = 0x20_3038),
            Some(Error::SharedPage(0x20_3038))
        );
        assert_eq!(error(|h| h[4] = h[3]), Some(Error::SharedPage(0x20_3018)));
        assert_eq!(error(|h| h.swap(1, 2)), Some(Error::WrongOrder(0x20_0000)));
    }

    #[test]
    fn a_program_has_at_most_sixteen_parts() {
        let with_parts = |count: u64| {
            let mut headers = REAL.to_vec();
            headers
                .extend((4..count).map(|n| (PT_LOAD, READ, 0, 0x20_1000 + n * PAGE_SIZE, 1, 1, 1)));
            headers
        };
        let most = file(&with_parts(16));
        assert_eq!(parse(&most).unwrap().parts().count(), MAX_PARTS);
        assert_eq!(
            parse(&file(&with_parts(17))).err(),
            Some(Error::TooManyParts)
        );
        // Headers of other kinds count only for the limit of all headers.
        let mut headers = with_parts(16);
        headers.resize(64, (0, 0, 0, 0, 0, 0, 0));
        assert_eq!(parse(&file(&headers)).err(), None);
        headers.resize(65, (0, 0, 0, 0, 0, 0, 0));
        assert_eq!(
            parse(&file(&headers)).err(),
            Some(Error::TooManyHeaders(65))
        );
    }

    #[test]
    fn a_program_starts_in_its_code() {
        let result = |start: u64| {
            let mut headers = REAL;
            // The code has 0x100 bytes of zeros at its end.
            headers[2].5 += 0x100;
            let mut file = file(&headers);
            file[START_FIELD..][..8].copy_from_slice(&start.to_le_bytes());
            parse(&file).err()
        };
        assert_eq!(result(0x20_1390), None);
        assert_eq!(result(0x20_2011), None);
        for start in [0, 0x20_0000, 0x20_138f, 0x20_2012, 0x20_3018, u64::MAX] {
            assert_eq!(result(start), Some(Error::StartOutsideCode(start)));
        }
    }

    #[test]
    fn an_error_has_a_text() {
        assert_eq!(
            Error::SharedPage(0x20_3038).to_string(),
            "the part at 0x203038 shares a page with the one before"
        );
        assert_eq!(
            Error::TooManyHeaders(65).to_string(),
            "65 program headers, at most 64 are allowed"
        );
    }

    /// Checks the rules for an accepted program, with numbers that cannot wrap around.
    fn check_rules(file: &[u8], program: &Program<'_>) {
        let page = u128::from(PAGE_SIZE);
        let mut end = u128::from(ALLOWED.start);
        let mut count = 0;
        let mut starts_in_code = false;
        for part in program.parts() {
            let first = u128::from(part.address);
            let last = first + u128::from(part.size) - 1;
            assert!(part.size > 0);
            assert!(first / page * page >= end, "two parts share a page");
            end = (last / page + 1) * page;
            assert_eq!(u128::from(part.pages.start), first / page * page);
            assert_eq!(u128::from(part.pages.end), end);
            assert!(part.data.len() as u64 <= part.size);
            assert!(part.data.is_empty() || file.as_ptr_range().contains(&part.data.as_ptr()));
            let start = u128::from(program.start());
            starts_in_code |= part.rights == Rights::ReadExecute
                && (first..first + part.data.len() as u128).contains(&start);
            count += 1;
        }
        assert!((1..=16).contains(&count));
        assert!(end <= u128::from(ALLOWED.end));
        assert!(starts_in_code);
    }

    /// Changes a few fields or bytes in ways that look random but are the same in every
    /// run. The parser must not panic, and what it accepts must keep all rules.
    #[test]
    fn random_changes_never_break_the_rules() {
        const STEPS: usize = if cfg!(miri) { 50 } else { 50_000 };
        // Numbers at a limit, where a check could be wrong by one or wrap around.
        let numbers = [
            0,
            1,
            8,
            PAGE_SIZE - 1,
            PAGE_SIZE,
            ALLOWED.start,
            0x20_1000,
            0x20_4000,
            ALLOWED.end - 1,
            ALLOWED.end,
            1 << 63,
            u64::MAX - PAGE_SIZE,
            u64::MAX,
        ];
        let mut seed = 1u64;
        // A linear congruential generator, with the constants of MMIX.
        let mut random = |limit: usize| {
            seed = seed
                .wrapping_mul(6_364_136_223_846_793_005)
                .wrapping_add(1_442_695_040_888_963_407);
            (seed >> 33) as usize % limit
        };
        let original = file(&REAL);
        let mut file = original.clone();
        let headers = 64 + REAL.len() * 56;
        let mut accepted = 0;
        for _ in 0..STEPS {
            file[..headers].copy_from_slice(&original[..headers]);
            for _ in 0..1 + random(3) {
                if random(2) == 0 {
                    file[random(headers)] = random(256) as u8;
                } else {
                    // A field of 8 bytes in a program header.
                    let field = 64 + random(REAL.len()) * 56 + 8 + random(6) * 8;
                    let mut number = numbers[random(numbers.len())];
                    if random(2) == 0 {
                        let old = file[field..].first_chunk().unwrap();
                        number = number.wrapping_add(u64::from_le_bytes(*old));
                    }
                    file[field..][..8].copy_from_slice(&number.to_le_bytes());
                }
            }
            if let Ok(program) = parse(&file) {
                check_rules(&file, &program);
                accepted += 1;
            }
        }
        // Many changes hit fields that Ferux ignores. If nearly all files were accepted or
        // refused, this test would check little.
        assert!(
            (STEPS / 10..STEPS * 9 / 10).contains(&accepted),
            "{accepted}"
        );
    }

    /// Fills all fields of the parts with numbers of every size.
    #[test]
    fn random_parts_never_break_the_rules() {
        const STEPS: usize = if cfg!(miri) { 50 } else { 20_000 };
        let mut seed = 2u64;
        // The generator from above. Only the upper half of its numbers looks random, so
        // two of them make 64 bits.
        let mut random = || {
            seed = seed
                .wrapping_mul(6_364_136_223_846_793_005)
                .wrapping_add(1_442_695_040_888_963_407);
            let high = seed >> 32;
            seed = seed
                .wrapping_mul(6_364_136_223_846_793_005)
                .wrapping_add(1_442_695_040_888_963_407);
            high << 32 | seed >> 32
        };
        let mut errors = std::collections::BTreeSet::new();
        for _ in 0..STEPS {
            let headers = [(); 2].map(|()| {
                // Only the three known flags. Others would refuse nearly every part.
                let flags = random() as u32 % 8;
                let [offset, address, size_in_file, size, alignment] =
                    [(); 5].map(|()| random() >> (random() % 64));
                (
                    PT_LOAD,
                    flags,
                    offset,
                    address,
                    size_in_file,
                    size,
                    alignment,
                )
            });
            let file = file(&headers);
            match parse(&file) {
                Ok(program) => check_rules(&file, &program),
                Err(error) => {
                    let name = format!("{error:?}");
                    errors.insert(name.split('(').next().unwrap().to_owned());
                }
            }
        }
        // Miri is slow, so it makes too few files for the last check.
        if cfg!(miri) {
            return;
        }
        // The numbers reach every check of a part.
        for name in [
            "MoreInFileThanInMemory",
            "WrongAlignment",
            "WritableAndExecutable",
            "NotReadable",
            "OutsideRange",
            "PartCutOff",
        ] {
            assert!(errors.contains(name), "{name}: {errors:?}");
        }
    }
}
