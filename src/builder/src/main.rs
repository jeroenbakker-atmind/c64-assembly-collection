use std::{fmt, path::Path};

use c64_colors::palette::Palette4;
use c64_colors::{colors::Color, palette};
use c64_encoder::intro::{Condition, Intro, IntroError, NewsprintThickness, ResourceMode};

#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord)]
enum Resource {
    Loading,
    Act1,
    Act2,
    Act3,
}

impl fmt::Display for Resource {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Resource::Loading => write!(f, "loading"),
            Resource::Act1 => write!(f, "act1"),
            Resource::Act2 => write!(f, "act2"),
            Resource::Act3 => write!(f, "act3"),
        }
    }
}

fn build_dev_disk() -> Result<(), IntroError> {
    let palette_1 = Palette4 {
        colors: [Color::Black, Color::Green, Color::LightGreen, Color::White],
    };
    Intro::new("intro_main")
        .drive_ready_refreshes(20)
        .allow_absolute_entry(true)
        .enable_debug()
        .debug_export("resources/debug/intro/")
        .resource(Resource::Loading, "resources/render/loading/", ResourceMode::BlackWhite)
        .resource(Resource::Act1, "resources/render/001/", ResourceMode::BlackWhite)
        .resource(
            Resource::Act2,
            "resources/render/002/",
            ResourceMode::MulticolorBayer4x4(palette_1),
        )
        .resource(
            Resource::Act3,
            "resources/render/003/",
            ResourceMode::BlackWhiteNewsprint(
                c64_encoder::intro::NewsprintRotation::Deg90,
                NewsprintThickness::TwoPixels,
            ),
        )
        .script(|script| {
            // Loading and Act 1 are black and white single-colour text.
            script.palette(Color::Black, Color::White);

            script.load(Resource::Loading);
            script.wait_loaded();
            script.load(Resource::Act1);
            script.repeat_until(Condition::LoadComplete, |body| {
                body.play(Resource::Loading);
            });
            script
                .load(Resource::Act2)
                .repeat_until(Condition::LoadComplete, |body| {
                    body.play(Resource::Act1);
                });
            script
                .load(Resource::Act3)
                .palette_multicolor(palette_1)
                .repeat_until(Condition::LoadComplete, |body| {
                    body.play(Resource::Act2);
                });
            script.palette(Color::Black, Color::White).play(Resource::Act3);
            Ok(())
        })?
        .write_disk(Path::new("development.D64"), "development", b"FYR", "intro")
}

fn build_dev_disk_office() -> Result<(), IntroError> {
    // The four-shade palette drives both Act 1's multicolour encoding and the
    // runtime VIC-II palette.
    let palette_1 = Palette4 {
        colors: [Color::Black, Color::Green, Color::LightGreen, Color::White],
    };
    Intro::new("intro_main")
        .drive_ready_refreshes(20)
        .allow_absolute_entry(true)
        .resource(
            Resource::Act1,
            "resources/render/001/",
            ResourceMode::MulticolorBayer2x2(palette_1),
        )
        .resource(
            Resource::Act2,
            "resources/render/002/",
            ResourceMode::BlackWhiteBayer2x2,
        )
        .script(|script| {
            script.load(Resource::Act1);
            script.wait_loaded();
            script.palette_multicolor(palette_1);
            script.repeat_count(4, |body| {
                body.play(Resource::Act1);
            });
            script.load(Resource::Act2);
            script.wait_loaded();
            script.palette(Color::Black, Color::White);
            script.repeat_count(64, |body| {
                body.play(Resource::Act2);
            });

            Ok(())
        })?
        .write_disk(Path::new("development.D64"), "development", b"FYR", "intro")
}

fn main() -> Result<(), IntroError> {
    build_dev_disk()
}
