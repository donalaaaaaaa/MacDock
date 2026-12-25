    use super::*;

    #[test]
    fn bottom_geometry_at_reference_size() {
        let e = DockEdge::Bottom;
        let b = 38.0;
        assert_eq!(b + (b * slot_gap(e)).floor(), 47.0);
        assert_eq!(thickness(e, b), 61.0);
        assert_eq!(crate::config::icon_cross(e, 61.0, icon_pad(e), b, 0.0), 10.0);
        assert_eq!(plate_radius(e), 20.0);
    }

    #[test]
    fn tab_command_requires_known_executable() {
        assert!(tab_app(r"C:\Program Files\browser\CHROME.EXE"));
        assert!(tab_app("Code.exe"));
        assert!(!tab_app("fakechrome.exe"));
        assert!(!tab_app("explorer.exe"));
    }

    #[test]
    fn wave_preserves_total_expansion_and_peak() {
        for j in 0..100 {
            let p = j as f64 / 100.0;
            let expanded: f64 = (-3..=4).map(|i| anim::wave(i as f64 - p, 3.0)).sum();
            assert!((expanded - 2.25).abs() < 1e-9);
        }
        assert_eq!(anim::wave(0.0, 3.0), 1.0);
        assert!(anim::wave(2.0, 3.0) < 0.07);
    }

    #[test]
    fn slow_sweep_keeps_plate_stationary() {
        for b in [24.0_f64, 38.0, 48.0, 64.0] {
            let pitch = b + (b * 0.24).floor();
            for j in 0..=256 {
                let p = pitch * j as f64 / 256.0;
                let correction: f64 = (-4..=5)
                    .map(|i| {
                        let d = i as f64 * pitch - p;
                        focus_offset(d, b, pitch, 1.0 + 0.55 * anim::wave(d, 3.0 * pitch), 1.0)
                    })
                    .sum();
                assert!(correction.abs() < 0.03, "shift={correction} at {p}");
            }
        }
    }

    #[test]
    fn icon_churn_keeps_hot_entries_and_bounds_memory() {
        let mut cache = IconCache::default();
        let key = |i: usize| (i.to_string(), None, None, 128, true);
        let image = Rc::new(Pixmap::new(128, 128).unwrap());
        cache.put(key(0), image.clone());
        for i in 1..2000 {
            assert!(cache.fetch(&key(0)).is_some());
            cache.put(key(i), image.clone());
            assert!(cache.bytes <= IconCache::LIMIT);
        }
        assert!(cache.fetch(&key(1)).is_none());
        assert_eq!(cache.bytes, cache.entries.len() * image.data().len());
    }

    #[test]
    fn mixed_dpi_refreshes_once_per_size_and_retains_invalidation() {
        let mut cache = TileState::default();
        let age = Duration::from_secs(28);
        for px in [64, 96] {
            let key = (None, px);
            assert!(cache.begin(&key, age));
            assert!(!cache.begin(&(None, 128), age));
            cache.publish(&key, |_| true, true);
        }
        assert_eq!(cache.serial, 2);
        cache.stale();
        assert!(cache.begin(&(None, 64), age));
    }
