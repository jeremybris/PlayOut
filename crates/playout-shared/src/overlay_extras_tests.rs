use crate::overlay_extras::frame_limit_options;

mod frame_limit_options_ {
    use super::*;

    #[test]
    fn lists_unlimited_first_then_the_presets() {
        assert_eq!(
            frame_limit_options(None),
            vec![0, 30, 40, 45, 60, 72, 90, 120]
        );
    }

    #[test]
    fn adds_the_display_rate_when_it_is_not_a_preset_in_order() {
        assert_eq!(
            frame_limit_options(Some(143.9)),
            vec![0, 30, 40, 45, 60, 72, 90, 120, 144]
        );
        assert_eq!(
            frame_limit_options(Some(100.0)),
            vec![0, 30, 40, 45, 60, 72, 90, 100, 120]
        );
    }

    #[test]
    fn does_not_repeat_a_preset_rate_and_ignores_nonsense() {
        assert_eq!(
            frame_limit_options(Some(60.0)),
            vec![0, 30, 40, 45, 60, 72, 90, 120]
        );
        assert_eq!(frame_limit_options(Some(f64::NAN)).len(), 8);
        assert_eq!(frame_limit_options(Some(1.0)).len(), 8);
    }
}
