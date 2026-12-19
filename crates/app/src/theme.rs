use rune::Color;
use rune_kit::{Kit, PaletteSeed};

/// SciGet brand palette derived cleanly in OKLab via `Kit::from_palette`.
/// Light: neutral off-white surface with SciGet orange accent (#EA580C).
/// Dark: deep neutral slate with bright SciGet orange accent (#F97316).
pub fn sciget_kit(dark: bool) -> Kit {
    if dark {
        Kit::from_palette(PaletteSeed {
            bg: Color::srgb(0x14171C),
            fg: Color::srgb(0xF2F4F7),
            accent: Color::srgb(0xF97316),
        })
    } else {
        Kit::from_palette(PaletteSeed {
            bg: Color::srgb(0xFAFAFB),
            fg: Color::srgb(0x1C2128),
            accent: Color::srgb(0xEA580C),
        })
    }
}
