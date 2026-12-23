use super::hint_button::{display_button, HintButton};

const ALL: [HintButton; 12] = [
    HintButton::A,
    HintButton::B,
    HintButton::X,
    HintButton::Y,
    HintButton::Lb,
    HintButton::Rb,
    HintButton::Lt,
    HintButton::Rt,
    HintButton::Start,
    HintButton::Select,
    HintButton::Dpad,
    HintButton::Rs,
];

#[test]
fn shows_the_standard_layout_when_a_b_are_not_swapped() {
    for button in ALL {
        assert_eq!(display_button(button, false), button);
    }
}

#[test]
fn swaps_only_a_and_b_when_the_swap_a_and_b_setting_is_on() {
    assert_eq!(display_button(HintButton::A, true), HintButton::B);
    assert_eq!(display_button(HintButton::B, true), HintButton::A);
    for button in ALL
        .into_iter()
        .filter(|b| *b != HintButton::A && *b != HintButton::B)
    {
        assert_eq!(display_button(button, true), button);
    }
}
