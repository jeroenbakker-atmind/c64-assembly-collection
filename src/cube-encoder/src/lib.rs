use c64::image_io::write_png::write_png;
use c64_encoder::{
    encoder::utils::print_vechex,
    evaluator::evaluate,
    render_resource::{encode_render_resource, RenderResource, ResourceMode, ResourceUsage},
};
use c64_encoder_reporting::reports::command_report::{build_command_summary, print_command_summary, CommandSummary};

/// Command-line entry point kept for the `encode_cube` example.
pub fn run() {
    let act1_summary = encode_act(1);
    let act2_summary = encode_act(2);
    print_command_summary(&[act1_summary, act2_summary]);
}

fn encode_act(act: u32) -> CommandSummary {
    let resource = RenderResource::from_path(format!("resources/render/{act:03}/"))
        .unwrap_or_else(|error| panic!("failed to load act {act}: {error}"));
    let encoded = encode_render_resource(&resource, ResourceMode::BlackWhite, &ResourceUsage::default())
        .unwrap_or_else(|error| panic!("failed to encode act {act}: {error}"));
    let bytes = encoded.frames.build();

    let frame_states = evaluate(&bytes);
    for (index, frame_state) in frame_states.iter().enumerate() {
        write_png(
            format!("resources/render/debug.{act:03}.{:04}.png", index).as_str(),
            frame_state,
        );
    }

    print_vechex(&bytes);
    println!("size in bytes: {:?}", bytes.len());

    build_command_summary(act, encoded.strategy, &encoded.frames, bytes.len())
}
