//! Drives a KWin session through `org_kde_kwin_fake_input` (see `scripts/smoke_kwin.sh`).
//!
//! Commands on stdin, one per line:
//! - `move X Y`
//! - `press` / `release` (left button)
//! - `sleep MS`
//! - `stroke X0 Y0 X1 Y1 POINTS INTERVAL_US` (wavy pointer motion)

use std::error::Error;
use std::io::BufRead;
use std::thread::sleep;
use std::time::Duration;

use wayland_client::globals::{GlobalListContents, registry_queue_init};
use wayland_client::protocol::wl_registry::{self, WlRegistry};
use wayland_client::{Connection, Dispatch, QueueHandle};
use wayland_protocols_plasma::fake_input::client::org_kde_kwin_fake_input::{
    self, OrgKdeKwinFakeInput,
};

const BTN_LEFT: u32 = 0x110;

struct Driver;

impl Dispatch<WlRegistry, GlobalListContents> for Driver {
    fn event(
        _: &mut Self,
        _: &WlRegistry,
        _: wl_registry::Event,
        _: &GlobalListContents,
        _: &Connection,
        _: &QueueHandle<Self>,
    ) {
    }
}

impl Dispatch<OrgKdeKwinFakeInput, ()> for Driver {
    fn event(
        _: &mut Self,
        _: &OrgKdeKwinFakeInput,
        _: org_kde_kwin_fake_input::Event,
        _: &(),
        _: &Connection,
        _: &QueueHandle<Self>,
    ) {
    }
}

fn main() -> Result<(), Box<dyn Error>> {
    let conn = Connection::connect_to_env()?;
    let (globals, mut queue) = registry_queue_init::<Driver>(&conn)?;
    let input: OrgKdeKwinFakeInput = globals.bind(&queue.handle(), 1..=4, ())?;
    input.authenticate("magicscribe-smoke".into(), "smoke test".into());
    queue.roundtrip(&mut Driver)?;

    for line in std::io::stdin().lock().lines() {
        let line = line?;
        let mut words = line.split_whitespace();
        let command = words.next().unwrap_or_default();
        let args = words.map(str::parse).collect::<Result<Vec<f64>, _>>()?;
        match (command, args.as_slice()) {
            ("", []) => {}
            ("move", &[x, y]) => input.pointer_motion_absolute(x, y),
            ("press", []) => input.button(BTN_LEFT, 1),
            ("release", []) => input.button(BTN_LEFT, 0),
            ("sleep", &[ms]) => sleep(Duration::from_millis(ms as u64)),
            ("stroke", &[x0, y0, x1, y1, points, interval]) => {
                for i in 0..=points as u32 {
                    let t = f64::from(i) / points;
                    let wave = 60.0 * (f64::from(i) * 0.15).sin();
                    input.pointer_motion_absolute(x0 + (x1 - x0) * t, y0 + (y1 - y0) * t + wave);
                    conn.flush()?;
                    sleep(Duration::from_micros(interval as u64));
                }
            }
            _ => return Err(format!("comando non valido: {line}").into()),
        }
        queue.roundtrip(&mut Driver)?;
    }
    Ok(())
}
