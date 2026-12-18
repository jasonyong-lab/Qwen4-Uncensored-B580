use super::*;
use std::{cell::{Cell, RefCell}, collections::VecDeque};

#[derive(Default)]
struct Fake {
    opened: Cell<u32>,
    snaps: Cell<u32>,
    closed: RefCell<Vec<u32>>,
    calls: RefCell<Vec<bool>>,
    deny_open: bool,
    deny_snapshot: bool,
    deny_compare: bool,
    counters: Option<(usize, usize, usize, usize)>,
    rows: RefCell<VecDeque<io::Result<Option<ProcessEntry>>>>,
}

impl Backend for Fake {
    type Handle = u32;
    fn open(&self, pid: u32) -> Option<u32> {
        self.opened.set(pid);
        if self.deny_open { None } else { Some(7) }
    }
    fn snapshot(&self) -> io::Result<u32> {
        self.snaps.set(self.snaps.get() + 1);
        if self.deny_snapshot { Err(io::Error::from_raw_os_error(5)) } else { Ok(8) }
    }
    fn close(&self, h: u32) { self.closed.borrow_mut().push(h); }
    fn memory(&self, h: u32) -> Option<MemoryBytes> {
        assert_eq!(h, 7);
        self.counters.map(|(ws, peak_ws, pf, peak_pf)| MemoryBytes {
            working_set_bytes: ws, peak_working_set_bytes: peak_ws,
            pagefile_bytes: pf, peak_pagefile_bytes: peak_pf,
        })
    }
    fn entry(&self, h: u32, first: bool) -> io::Result<Option<ProcessEntry>> {
        assert_eq!(h, 8);
        self.calls.borrow_mut().push(first);
        self.rows.borrow_mut().pop_front().expect("fixture must include a terminal outcome")
    }
    fn eq_name(&self, lhs: &[u16], rhs: &[u16]) -> io::Result<bool> {
        if self.deny_compare {
            return Err(io::Error::from_raw_os_error(87));
        }
        // Fixture comparison only; kernel's Unicode table is not exercised here.
        let fold = |c| if (65..=90).contains(&c) { c + 32 } else { c };
        Ok(lhs.iter().copied().map(fold).eq(rhs.iter().copied().map(fold)))
    }
}

fn utf16(s: &str) -> Vec<u16> { s.encode_utf16().collect() }
fn row(pid: u32, name: &str) -> io::Result<Option<ProcessEntry>> {
    let mut entry = ProcessEntry::empty();
    let units = utf16(name);
    entry.name[..units.len()].copy_from_slice(&units);
    entry.pid = pid;
    Ok(Some(entry))
}

#[test]
fn invalid_pid_and_denied_open_do_not_close_anything() {
    let fake = Fake { deny_open: true, ..Fake::default() };
    assert_eq!(query(&fake, 0), None);
    assert_eq!(fake.opened.get(), 0);
    assert_eq!(query(&fake, 42), None);
    assert_eq!(fake.opened.get(), 42);
    assert!(fake.closed.borrow().is_empty());
}

#[test]
fn query_success_preserves_large_values_and_closes_once() {
    let fake = Fake { counters: Some((11, 22, usize::MAX - 1, usize::MAX)), ..Fake::default() };
    assert_eq!(query(&fake, 12), Some(MemoryBytes {
        working_set_bytes: 11, peak_working_set_bytes: 22,
        pagefile_bytes: usize::MAX - 1, peak_pagefile_bytes: usize::MAX,
    }));
    assert_eq!(&*fake.closed.borrow(), &[7]);
}

#[test]
fn failed_memory_query_still_closes_once() {
    let fake = Fake::default();
    assert_eq!(query(&fake, 42), None);
    assert_eq!(&*fake.closed.borrow(), &[7]);
}

#[test]
fn exact_case_insensitive_name_returns_only_unique_sorted_nonzero_ids() {
    let fake = Fake { rows: RefCell::new(VecDeque::from([
        row(9, "TEST.EXE"), row(0, "test.exe"), row(1, "prefix-test.exe"),
        row(4, "test.exe"), row(9, "TeSt.exe"), row(2, "test.exe.bak"), Ok(None),
    ])), ..Fake::default() };
    assert_eq!(scan(&fake, &utf16("test.exe")).unwrap(), vec![4, 9]);
    assert_eq!(&*fake.closed.borrow(), &[8]);
    assert_eq!(&*fake.calls.borrow(), &[true, false, false, false, false, false, false]);
}

#[test]
fn empty_snapshot_and_no_match_are_successes() {
    for rows in [VecDeque::from([Ok(None)]), VecDeque::from([row(1, "other.exe"), Ok(None)])] {
        let fake = Fake { rows: RefCell::new(rows), ..Fake::default() };
        assert!(scan(&fake, &utf16("test.exe")).unwrap().is_empty());
        assert_eq!(&*fake.closed.borrow(), &[8]);
    }
}

#[test]
fn invalid_filename_is_rejected_before_opening_snapshot() {
    let fake = Fake::default();
    for name in ["", "a/b.exe", "a\\b.exe", "C:thing.exe", "nul\0.exe", "*.exe"] {
        assert_eq!(scan(&fake, &utf16(name)).unwrap_err().kind(), io::ErrorKind::InvalidInput);
    }
    assert_eq!(fake.snaps.get(), 0);
}

#[test]
fn snapshot_failure_and_iteration_failure_are_not_no_match() {
    let fake = Fake { deny_snapshot: true, ..Fake::default() };
    assert_eq!(scan(&fake, &utf16("test.exe")).unwrap_err().raw_os_error(), Some(5));
    assert!(fake.closed.borrow().is_empty());
    for rows in [VecDeque::from([Err(io::Error::from_raw_os_error(5))]),
                 VecDeque::from([row(77, "test.exe"), Err(io::Error::from_raw_os_error(5))])] {
        let fake = Fake { rows: RefCell::new(rows), ..Fake::default() };
        assert_eq!(scan(&fake, &utf16("test.exe")).unwrap_err().raw_os_error(), Some(5));
        assert_eq!(&*fake.closed.borrow(), &[8]);
    }
}

#[test]
fn comparison_failure_and_bad_row_close_snapshot() {
    let fake = Fake { deny_compare: true, rows: RefCell::new(VecDeque::from([row(1, "test.exe")])),
        ..Fake::default() };
    assert_eq!(scan(&fake, &utf16("test.exe")).unwrap_err().raw_os_error(), Some(87));
    assert_eq!(&*fake.closed.borrow(), &[8]);
    let mut entry = ProcessEntry::empty();
    entry.pid = 2;
    entry.name.fill(65);
    let fake = Fake { rows: RefCell::new(VecDeque::from([Ok(Some(entry))])), ..Fake::default() };
    assert_eq!(scan(&fake, &utf16("test.exe")).unwrap_err().kind(), io::ErrorKind::InvalidData);
    assert_eq!(&*fake.closed.borrow(), &[8]);
}

#[test]
fn first_ascii_preserves_native_order_and_does_not_read_a_later_error() {
    let fake = Fake {
        deny_compare: true,
        rows: RefCell::new(VecDeque::from([
            row(0, "target.exe"), row(9, "TARGET.EXE"), row(4, "target.exe"),
            Err(io::Error::from_raw_os_error(5)),
        ])),
        ..Fake::default()
    };
    assert_eq!(scan_first_ascii(&fake, &utf16("target.exe")).unwrap(), Some(9));
    assert_eq!(&*fake.calls.borrow(), &[true, false]);
    assert_eq!(fake.rows.borrow().len(), 2);
    assert_eq!(&*fake.closed.borrow(), &[8]);
}

#[test]
fn first_ascii_short_circuits_an_immediately_following_error() {
    let fake = Fake {
        rows: RefCell::new(VecDeque::from([
            row(9, "TARGET.EXE"), Err(io::Error::from_raw_os_error(5)),
        ])), ..Fake::default()
    };
    assert_eq!(scan_first_ascii(&fake, &utf16("target.exe")).unwrap(), Some(9));
    assert_eq!(&*fake.calls.borrow(), &[true]);
    assert_eq!(fake.rows.borrow().len(), 1);
    assert_eq!(&*fake.closed.borrow(), &[8]);
}

#[test]
fn first_ascii_is_exact_and_preserves_non_ascii_utf16_units() {
    let fake = Fake {
        deny_compare: true,
        rows: RefCell::new(VecDeque::from([
            row(1, "T\u{c9}ST.EXE"), row(2, "t\u{e9}st.exe.bak"), row(3, "XT\u{e9}ST.exe"),
            row(4, "T\u{e9}ST.EXE"), Ok(None),
        ])),
        ..Fake::default()
    };
    assert_eq!(scan_first_ascii(&fake, &utf16("t\u{e9}st.exe")).unwrap(), Some(4));
    assert_eq!(&*fake.calls.borrow(), &[true, false, false, false]);
    assert_eq!(&*fake.closed.borrow(), &[8]);
}

#[test]
fn first_ascii_distinguishes_no_match_and_errors_before_any_match() {
    let fake = Fake {
        rows: RefCell::new(VecDeque::from([row(1, "other.exe"), Ok(None)])),
        ..Fake::default()
    };
    assert_eq!(scan_first_ascii(&fake, &utf16("target.exe")).unwrap(), None);
    assert_eq!(&*fake.closed.borrow(), &[8]);

    let fake = Fake {
        rows: RefCell::new(VecDeque::from([
            row(1, "other.exe"), Err(io::Error::from_raw_os_error(5)), row(9, "TARGET.EXE"),
        ])),
        ..Fake::default()
    };
    assert_eq!(scan_first_ascii(&fake, &utf16("target.exe")).unwrap_err().raw_os_error(), Some(5));
    assert_eq!(fake.rows.borrow().len(), 1);
    assert_eq!(&*fake.closed.borrow(), &[8]);

    let fake = Fake { deny_snapshot: true, ..Fake::default() };
    assert_eq!(scan_first_ascii(&fake, &utf16("target.exe")).unwrap_err().raw_os_error(), Some(5));
    assert!(fake.closed.borrow().is_empty());

    let fake = Fake::default();
    assert_eq!(scan_first_ascii(&fake, &utf16("C:\\target.exe")).unwrap_err().kind(), io::ErrorKind::InvalidInput);
    assert_eq!(fake.snaps.get(), 0);
}
