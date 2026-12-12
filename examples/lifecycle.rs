use render_bridge::{Color, Error, FrameContext, KeyCode, install, is_installed, stop};

fn main() -> Result<(), Error> {
    let mut menu_open = true;

    match install(move |ctx: &mut FrameContext<'_>| {
        for event in ctx.key_events() {
            if event.key == KeyCode::INSERT && event.pressed && !event.repeat {
                menu_open = !menu_open;
            }
        }

        let [w, h] = ctx.viewport();
        let dt = ctx.delta_time();
        let canvas = ctx.canvas();
        canvas.line([0.0, 0.0], [w, h], Color::rgba8(255, 80, 80, 255), 1.5);
        canvas.rect(
            [20.0, 20.0],
            [180.0, 90.0],
            Color::rgba8(80, 255, 120, 255),
            2.0,
        );
        canvas.rect_filled([24.0, 24.0], [176.0, 86.0], Color::rgba8(0, 0, 0, 140));
        canvas.text(
            [32.0, 42.0],
            Color::rgba_f32(1.0, 1.0, 1.0, 1.0),
            &format!("dt: {dt:.4}s"),
        );

        if menu_open {
            ctx.menu(|ui| {
                ui.window("render-bridge").build(|| {
                    ui.text("Menu exposed directly via &mut imgui::Ui");
                });
            });
        }
    }) {
        Ok(()) => {}
        Err(Error::UnsupportedBackend) => {
            println!("install skipped: opengl32.dll is not loaded in this standalone process");
            return Ok(());
        }
        Err(err) => return Err(err),
    }

    assert!(is_installed());
    println!("installed = {}", is_installed());

    stop()?;
    assert!(!is_installed());
    println!("installed after stop = {}", is_installed());

    Ok(())
}
