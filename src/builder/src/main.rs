use std::{fmt, path::Path};

use c64_colors::colors::Color;
use c64_colors::palette::Palette4;
use c64_encoder::intro::{Condition, Intro, IntroError, ResourceMode};

#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord)]
enum Resource {
    Loading,
    Act1,
    Act2,
}

impl fmt::Display for Resource {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Resource::Loading => write!(f, "loading"),
            Resource::Act1 => write!(f, "act1"),
            Resource::Act2 => write!(f, "act2"),
        }
    }
}

fn build_dev_disk() -> Result<(), IntroError> {
    Intro::new("intro_main")
        .drive_ready_refreshes(20)
        .allow_absolute_entry(true)
        .resource(Resource::Loading, "resources/render/loading/", ResourceMode::BlackWhite)
        .resource(
            Resource::Act1,
            "resources/render/001/",
            ResourceMode::BlackWhiteBayer2x2,
        )
        .resource(
            Resource::Act2,
            "resources/render/002/",
            ResourceMode::BlackWhite,
        )
        .script(|resources, script| {
            let loading_animation = resources.get(Resource::Loading)?;
            let act1 = resources.get(Resource::Act1)?;
            let act2 = resources.get(Resource::Act2)?;

            // Loading and Act 1 are black and white single-colour text.
            script.palette(Color::Black, Color::White);

            script.load(loading_animation);
            script.wait_loaded();
            script.load(act1);
            script.repeat_until(Condition::LoadComplete, |body| {
                body.play(loading_animation);
            });
            script.load(act2);
            script.repeat_until(Condition::LoadComplete, |body| {
                body.play(loading_animation);
            });
            script.play(act1);
            // Act 2 uses a four-shade greyscale multicolour palette.
            script.palette_multicolor(Palette4 {
                colors: [Color::Black, Color::DarkGrey, Color::LightGrey, Color::White],
            });
            script.play(act2);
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
        .resource(Resource::Act1, "resources/render/001/", ResourceMode::MulticolorBayer2x2(palette_1))
        .script(|resources, script| {
            let act1 = resources.get(Resource::Act1)?;
            script.load(act1);
            script.wait_loaded();
            script.palette_multicolor(palette_1);
            script.repeat_count(64, |body| {
                body.play(act1);
            });

            Ok(())
        })?
        .write_disk(Path::new("development.D64"), "development", b"FYR", "intro")
}

fn main() -> Result<(), IntroError> {
    build_dev_disk_office()
}
