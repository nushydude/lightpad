//! Pure unit tests for tab helpers (ordering, hibernation selection, closed-tab caps).

use std::{
    path::PathBuf,
    time::{Duration, Instant},
};

use crate::{
    document::Language,
    window::{needs_lazy_hwnd, should_clear_split_clone},
};

use super::{
    hibernate::{HibernateCandidate, select_tabs_to_hibernate},
    mode::{
        CLOSED_TAB_MAX_ENTRIES, CLOSED_TAB_MAX_ENTRY_BYTES, CLOSED_TAB_MAX_TOTAL_BYTES, ClosedTab,
        closed_tab_retained_bytes, push_closed_tab,
    },
    reorder_close::clamp_tab_insert,
};

#[test]
fn clamp_tab_insert_respects_pinned_boundary() {
    // Same window [P0, P1, U2, U3]: removing P0 leaves pinned_count=1, total_without=3.
    assert_eq!(clamp_tab_insert(true, 1, 3, 0), 0);
    assert_eq!(clamp_tab_insert(true, 1, 3, 3), 1);

    // Same window [P0, P1, U2, U3]: removing U3 leaves pinned_count=2, total_without=3.
    assert_eq!(clamp_tab_insert(false, 2, 3, 0), 2);
    assert_eq!(clamp_tab_insert(false, 2, 3, 1), 2);
    assert_eq!(clamp_tab_insert(false, 2, 3, 3), 3);

    // Cross-window into [P0, U1]: pinned_count=1, total=2.
    assert_eq!(clamp_tab_insert(true, 1, 2, 2), 1);
    assert_eq!(clamp_tab_insert(false, 1, 2, 0), 1);
    assert_eq!(clamp_tab_insert(false, 1, 2, 2), 2);

    // No pinned tabs: full range.
    assert_eq!(clamp_tab_insert(false, 0, 3, 0), 0);
    assert_eq!(clamp_tab_insert(false, 0, 3, 9), 3);
}

#[test]
fn select_tabs_to_hibernate_keeps_hot_lru_and_respects_idle_and_eligibility() {
    let now = Instant::now();
    let old = now - Duration::from_secs(120);
    let fresh = now - Duration::from_secs(10);
    let idle = Duration::from_secs(60);

    let candidates = vec![
        HibernateCandidate {
            index: 0,
            last_active_at: old,
            eligible: true,
            hydrated: true,
        },
        HibernateCandidate {
            index: 1,
            last_active_at: old + Duration::from_secs(5),
            eligible: false, // e.g., unflushed dirty tab or split pane
            hydrated: true,
        },
        HibernateCandidate {
            index: 2,
            last_active_at: old + Duration::from_secs(10),
            eligible: true,
            hydrated: false, // already hibernated
        },
        HibernateCandidate {
            index: 3,
            last_active_at: fresh,
            eligible: true,
            hydrated: true,
        },
        HibernateCandidate {
            index: 4,
            last_active_at: now - Duration::from_secs(5),
            eligible: true,
            hydrated: true,
        },
        HibernateCandidate {
            index: 5,
            last_active_at: now - Duration::from_secs(1),
            eligible: true,
            hydrated: true,
        },
        HibernateCandidate {
            index: 6,
            last_active_at: now,
            eligible: true,
            hydrated: true,
        },
    ];

    // Hot limit 4 with 6 hydrated tabs (0, 1, 3, 4, 5, 6):
    // Hot 4 are 6, 5, 4, 3. Cold 2 are 1 (ineligible) and 0 (eligible & idle).
    assert_eq!(select_tabs_to_hibernate(&candidates, now, 4, idle), vec![0]);

    // If hot limit >= hydrated count (6), nothing is evicted even if old.
    assert!(select_tabs_to_hibernate(&candidates, now, 6, idle).is_empty());

    // If idle threshold is higher than age, nothing is evicted.
    assert!(select_tabs_to_hibernate(&candidates, now, 4, Duration::from_secs(300)).is_empty());
}

#[test]
fn closed_tabs_enforces_per_entry_total_bytes_and_count_caps() {
    let mut closed = Vec::new();
    let make_untitled = |size: usize, label: &str| ClosedTab {
        path: None,
        label: label.into(),
        text: Some("x".repeat(size)),
        language: Language::Plain,
        language_locked: false,
    };
    let make_file = |name: &str| ClosedTab {
        path: Some(PathBuf::from(name)),
        label: name.into(),
        text: None,
        language: Language::Plain,
        language_locked: false,
    };

    // Per-entry cap rejects untitled buffers > 512 KiB.
    assert!(!push_closed_tab(
        &mut closed,
        make_untitled(CLOSED_TAB_MAX_ENTRY_BYTES + 1, "huge")
    ));
    assert!(closed.is_empty());

    // Total byte cap (2 MiB) evicts oldest entries.
    for i in 0..5 {
        assert!(push_closed_tab(
            &mut closed,
            make_untitled(500 * 1024, &format!("u{i}"))
        ));
    }
    let total: usize = closed.iter().map(closed_tab_retained_bytes).sum();
    assert!(total <= CLOSED_TAB_MAX_TOTAL_BYTES);
    assert_eq!(closed.len(), 4);
    assert_eq!(closed[0].label, "u1");
    assert_eq!(closed[3].label, "u4");

    // Disk tabs have no retained text body and are capped only by count (16).
    closed.clear();
    for i in 0..20 {
        assert!(push_closed_tab(
            &mut closed,
            make_file(&format!("f{i}.txt"))
        ));
    }
    assert_eq!(closed.len(), CLOSED_TAB_MAX_ENTRIES);
    assert_eq!(closed[0].label, "f4.txt");
    assert_eq!(closed[15].label, "f19.txt");
}

#[test]
fn split_clone_lazy_and_clear_guards() {
    assert!(!should_clear_split_clone(false, true, 100));
    assert!(!should_clear_split_clone(true, false, 0));
    assert!(should_clear_split_clone(true, true, 0));
    assert!(should_clear_split_clone(true, false, 42));

    assert!(!needs_lazy_hwnd(false, true));
    assert!(!needs_lazy_hwnd(true, false));
    assert!(needs_lazy_hwnd(true, true));
}
