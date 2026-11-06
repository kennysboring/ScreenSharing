//! Capture probe (etapa 3b): portal + PipeWire DMA-BUF + import + VPP into the last-frame
//! surface, printing fps, VPP time and surface cache hits/misses every second. No encoding:
//! nothing reaches the VCE.
//!
//! cargo run --release -p screen-capture --features capture --example capture-probe -- \
//!     [--seconds N] [--dump-frame /path/outside/git/frame.png] [--forget-screen]

use screen_capture::{
    dump, portal,
    thread::{self, CaptureOptions},
    token::TokenStore,
};
use std::{path::PathBuf, process::ExitCode, time::Duration};
use vaapi_encoder::kernel;

struct Args {
    seconds: u64,
    dump_frame: Option<PathBuf>,
    forget_screen: bool,
}

fn parse_args() -> Result<Args, String> {
    let mut args = Args {
        seconds: 30,
        dump_frame: None,
        forget_screen: false,
    };
    let mut it = std::env::args().skip(1);
    while let Some(arg) = it.next() {
        match arg.as_str() {
            "--seconds" => {
                args.seconds = it
                    .next()
                    .and_then(|s| s.parse().ok())
                    .filter(|&s| s > 0)
                    .ok_or("--seconds needs a positive number")?;
            }
            "--dump-frame" => {
                args.dump_frame = Some(it.next().ok_or("--dump-frame needs a file path")?.into());
            }
            "--forget-screen" => args.forget_screen = true,
            other => return Err(format!("unknown argument {other}")),
        }
    }
    Ok(args)
}

async fn run() -> Result<(), String> {
    let args = parse_args()?;
    // Same lock as the encoder: this machine's GPU only runs this work on 6.18 LTS
    let release = kernel::running_release().map_err(|e| format!("kernel release: {e}"))?;
    if !kernel::encode_allowed(&release) {
        return Err(format!(
            "kernel {release}: only run on {}x (LTS)",
            kernel::SAFE_KERNEL_PREFIX
        ));
    }
    if let Some(path) = &args.dump_frame {
        dump::check_dump_path(path)?;
    }
    let store = TokenStore::from_env().map_err(|e| format!("restore token: {e}"))?;
    if args.forget_screen {
        store
            .forget()
            .map_err(|e| format!("forgetting the screen choice: {e}"))?;
        eprintln!("forgot the stored screen choice");
    }

    let mut portal = portal::open(&store)
        .await
        .map_err(|e| format!("portal: {e}"))?;
    eprintln!("portal: node {}, size {:?}", portal.node_id, portal.size);
    let fd = portal
        .fd
        .take()
        .ok_or("the portal session has no PipeWire fd")?;
    let (control, handle) = thread::spawn(
        portal.node_id,
        fd,
        CaptureOptions {
            dump_frame: args.dump_frame,
        },
    )
    .map_err(|e| format!("starting the capture thread: {e}"))?;

    let mut done = tokio::task::spawn_blocking(move || handle.join());
    let deadline = tokio::time::sleep(Duration::from_secs(args.seconds));
    tokio::pin!(deadline);
    let joined = tokio::select! {
        joined = &mut done => joined,
        _ = &mut deadline => { control.stop(); done.await }
        _ = tokio::signal::ctrl_c() => { control.stop(); done.await }
        () = portal.closed() => { control.portal_closed(); done.await }
    };

    if let Err(e) = portal.close().await {
        eprintln!("portal: closing the session: {e}");
    }
    match joined {
        Ok(Ok(outcome)) => outcome.map_err(|reason| reason.to_string()),
        Ok(Err(_)) => Err("the capture thread panicked".to_owned()),
        Err(e) => Err(format!("waiting for the capture thread: {e}")),
    }
}

#[tokio::main]
async fn main() -> ExitCode {
    match run().await {
        Ok(()) => ExitCode::SUCCESS,
        Err(e) => {
            eprintln!("capture-probe: {e}");
            ExitCode::FAILURE
        }
    }
}
