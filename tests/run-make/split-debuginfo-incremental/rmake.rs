//! Regression test for <https://github.com/rust-lang/rust/issues/167153>.
//!
//! With `-Csplit-debuginfo=unpacked` and incremental compilation, an object reused from the
//! incremental cache refers to its `.dwo` file by the name recorded when it was compiled. That
//! name must still resolve after later sessions, even if the `.dwo` files were deleted in between,
//! as Cargo's cleanup of the output directory does. Rebuilds must not accumulate `.dwo` files
//! (#161824), and must not write through existing ones, which may be hard-linked into the
//! incremental cache (#139407).

//@ only-linux
//@ ignore-cross-compile
//@ ignore-riscv64 (https://github.com/llvm/llvm-project/issues/56642)
// FIXME: Once GCC backend is fixed, remove this `ignore-backends`.
//@ ignore-backends: gcc

use std::collections::BTreeMap;
use std::os::unix::fs::MetadataExt;
use std::path::{Path, PathBuf};
use std::rc::Rc;

use gimli::{DwarfFileType, DwoId, EndianRcSlice, Reader, RunTimeEndian};
use object::{Object, ObjectSection};
use run_make_support::{
    bin_name, cwd, gimli, has_extension, object, rfs, run_in_tmpdir, rustc, shallow_find_files,
};

const SOURCE: &str = r#"
mod a {
    #[inline(never)]
    pub fn a() -> u32 { 1 }
}
mod b {
    #[inline(never)]
    pub fn b() -> u32 {
        let value_VALUE = VALUE;
        value_VALUE
    }
}
mod c {
    #[inline(never)]
    pub fn c() -> u32 { 3 }
}
fn main() {
    println!("{}", a::a() + b::b() + c::c());
}
"#;

const REMAPPED: &str = "/remapped";

struct Setup {
    split_dwarf_out_dir: Option<&'static str>,
    remap: bool,
}

impl Setup {
    /// Compiles `main.rs` with `b::b()` returning `value`. Changing it recompiles only the CGU of
    /// `mod b`, and changes its `.dwo`, which has the name of the local variable.
    fn compile(&self, value: u32) {
        rfs::write("main.rs", SOURCE.replace("VALUE", &value.to_string()));
        let mut rustc = rustc();
        rustc
            .input("main.rs")
            .incremental("incr")
            .debuginfo("2")
            .split_debuginfo("unpacked")
            .split_dwarf_out_dir(self.split_dwarf_out_dir);
        if self.remap {
            rustc.remap_path_prefix(cwd(), REMAPPED);
        }
        rustc.run();
    }

    fn dwo_files(&self) -> Vec<PathBuf> {
        let dir = self.split_dwarf_out_dir.map_or_else(cwd, |dir| cwd().join(dir));
        shallow_find_files(dir, |path| has_extension(path, "dwo"))
    }

    /// Checks that each `.dwo` file the executable refers to exists and matches its skeleton unit.
    #[track_caller]
    fn check_dwo_references(&self) {
        let references = dwo_references(Path::new(&bin_name("main")));
        assert!(references.len() >= 4, "expected a skeleton unit per CGU: {references:?}");
        for (mut path, dwo_id) in references {
            if self.remap {
                let relative = path.strip_prefix(REMAPPED).expect("recorded path isn't remapped");
                path = cwd().join(relative);
            }
            assert!(path.exists(), "the executable refers to missing {}", path.display());
            assert_eq!(dwo_ids(&path), [dwo_id], "{} doesn't match its skeleton", path.display());
        }
    }

    fn run(&self) {
        if let Some(dir) = self.split_dwarf_out_dir {
            rfs::create_dir(dir);
        }

        self.compile(1);
        self.check_dwo_references();
        let dwo_count = self.dwo_files().len();

        // Delete the `.dwo` files, as Cargo does before compiling. The CGUs that the next session
        // reuses must get theirs back under the names their objects recorded.
        for path in self.dwo_files() {
            rfs::remove_file(path);
        }
        self.compile(2);
        self.check_dwo_references();
        assert_eq!(self.dwo_files().len(), dwo_count);

        // The next session must replace these files rather than write through them.
        rfs::create_dir("links");
        let mut links = BTreeMap::new();
        for path in self.dwo_files() {
            let link = Path::new("links").join(path.file_name().unwrap());
            std::fs::hard_link(&path, &link).unwrap();
            let contents = rfs::read(&path);
            links.insert(path, (link, contents));
        }
        self.compile(3);
        self.check_dwo_references();
        assert_eq!(self.dwo_files().len(), dwo_count);
        for (path, (link, contents)) in &links {
            assert!(rfs::read(link) == *contents, "{} was written through", path.display());
        }
        // Unless the session gave some CGU a `.dwo` with new contents and reused others, the check
        // above proves nothing.
        assert!(links.iter().any(|(path, (_, contents))| rfs::read(path) != *contents));
        assert!(links.iter().any(|(path, (link, _))| same_file(path, link)));

        // Nothing changed, so this session reuses every CGU.
        self.compile(3);
        self.check_dwo_references();
        assert_eq!(self.dwo_files().len(), dwo_count);
    }
}

fn same_file(a: &Path, b: &Path) -> bool {
    let (a, b) = (rfs::metadata(a), rfs::metadata(b));
    (a.dev(), a.ino()) == (b.dev(), b.ino())
}

fn load_dwarf(path: &Path, file_type: DwarfFileType) -> gimli::Dwarf<EndianRcSlice<RunTimeEndian>> {
    let data = rfs::read(path);
    let obj = object::File::parse(data.as_slice()).unwrap();
    let endian = if obj.is_little_endian() { RunTimeEndian::Little } else { RunTimeEndian::Big };
    let mut dwarf = gimli::Dwarf::load(|section| -> Result<_, ()> {
        let name = match file_type {
            DwarfFileType::Main => Some(section.name()),
            DwarfFileType::Dwo => section.dwo_name(),
        };
        let data = name.and_then(|name| obj.section_by_name(name));
        let data = data.map(|section| section.uncompressed_data().unwrap());
        Ok(EndianRcSlice::new(Rc::from(data.unwrap_or_default().as_ref()), endian))
    })
    .unwrap();
    dwarf.file_type = file_type;
    dwarf
}

/// Returns the `.dwo` paths recorded by the skeleton units in `path`, with their DWO ids.
fn dwo_references(path: &Path) -> Vec<(PathBuf, DwoId)> {
    let dwarf = load_dwarf(path, DwarfFileType::Main);
    let mut references = Vec::new();
    let mut units = dwarf.units();
    while let Some(header) = units.next().unwrap() {
        let unit = dwarf.unit(header).unwrap();
        let Some(dwo_name) = unit.dwo_name().unwrap() else { continue };
        let dwo_name = dwarf.attr_string(&unit, dwo_name).unwrap();
        let mut dwo_path = PathBuf::new();
        if let Some(comp_dir) = &unit.comp_dir {
            dwo_path.push(&*comp_dir.to_string_lossy().unwrap());
        }
        dwo_path.push(&*dwo_name.to_string_lossy().unwrap());
        references.push((dwo_path, unit.dwo_id.unwrap()));
    }
    references
}

/// Returns the DWO ids of the split units in the `.dwo` file at `path`.
fn dwo_ids(path: &Path) -> Vec<DwoId> {
    let dwarf = load_dwarf(path, DwarfFileType::Dwo);
    let mut ids = Vec::new();
    let mut units = dwarf.units();
    while let Some(header) = units.next().unwrap() {
        ids.push(dwarf.unit(header).unwrap().dwo_id.unwrap());
    }
    ids
}

fn main() {
    run_in_tmpdir(|| Setup { split_dwarf_out_dir: None, remap: false }.run());
    run_in_tmpdir(|| Setup { split_dwarf_out_dir: Some("dwo"), remap: false }.run());
    run_in_tmpdir(|| Setup { split_dwarf_out_dir: None, remap: true }.run());
}
