use std::io::{self, Write};
use std::path::PathBuf;
use std::process::ExitCode;

use wsm::{Engine, Machine, Memory};

const TEXT: u64 = 0x1_0000_0000;
const DATA: u64 = 0x1_0001_0000;
const MESSAGE: &[u8] = b"Hello from WSM arm64!\n";
const SVC: u32 = 0xd400_1001; // svc #0x80

fn demo(engine: Engine) -> Result<Machine, String> {
    let words = [
        0xd280_0010, // movz x16, #0
        0xd100_7210, // sub  x16, x16, #28   (task_self_trap)
        SVC,
        0x9100_0009, // add  x9, x0, #0      (keep the port name)
        0xd280_008a, // movz x10, #4
        0xf100_054a, // subs x10, x10, #1
        0x54ff_ffe1, // b.ne -4
        0xd280_0020, // movz x0, #1          (stdout)
        // x1 = 0x1_0001_0000 using MOVZ + ADD (imm, lsl #12): 0x10 << 12 = 0x10000
        0xd2c0_0021, // movz x1, #0x1, lsl #32
        0x9140_4021, // add  x1, x1, #0x10, lsl #12
        0xd280_0002 | ((MESSAGE.len() as u32) << 5),
        0xd280_0090, // movz x16, #4         (write)
        SVC,
        0x9100_000b, // add  x11, x0, #0     (bytes written)
        0xd280_0000, // movz x0, #0
        0xd280_0030, // movz x16, #1         (exit)
        SVC,
    ];
    let mut data = Memory::new(DATA, 16384);
    assert!(data.write(DATA, MESSAGE));
    let mut vm = Machine::new(TEXT, &words, data)?;
    if vm.run(engine, 1000)? != Some(0)
        || vm.cpu.x[9] == 0
        || vm.cpu.x[10] != 0
        || vm.cpu.x[11] != MESSAGE.len() as u64
        || vm.kernel.stdout != MESSAGE
    {
        return Err(format!("{engine:?} guest result mismatch"));
    }
    Ok(vm)
}

fn run_demo() -> Result<(), String> {
    let reference = demo(Engine::Interpreter)?;
    #[cfg(all(windows, target_arch = "x86_64"))]
    {
        let native = demo(Engine::Jit)?;
        if native.cpu != reference.cpu
            || native.kernel != reference.kernel
            || native.memory != reference.memory
        {
            return Err("Baseline JIT and interpreter disagree".into());
        }
        let dynarmic = demo(Engine::Dynarmic)?;
        if dynarmic.cpu != reference.cpu
            || dynarmic.kernel != reference.kernel
            || dynarmic.memory != reference.memory
        {
            return Err("Dynarmic and interpreter disagree".into());
        }
        println!(
            "Windows x64 Baseline JIT & x86sim/dynarmic match interpreter. task_self={:#x}, write={}, exit=0",
            native.cpu.x[9], native.cpu.x[11]
        );
    }
    #[cfg(not(all(windows, target_arch = "x86_64")))]
    eprintln!("Interpreter only. The JIT backends require Windows x64.");
    io::stdout()
        .write_all(&reference.kernel.stdout)
        .map_err(|e| e.to_string())
}

#[cfg(all(windows, target_arch = "x86_64"))]
fn run_guest_cli(args: &[String]) -> Result<i32, String> {
    let mut system_services = false;
    let mut desktop = false;
    let mut runtime_dir: Option<PathBuf> = None;
    let mut cwd = "/".to_string();
    let mut trace_syscalls = false;
    let mut trace_exec = false;
    let mut i = 0usize;
    while i < args.len() {
        match args[i].as_str() {
            "--runtime" => {
                i += 1;
                runtime_dir = Some(PathBuf::from(
                    args.get(i).ok_or("--runtime requires a directory path")?,
                ));
            }
            "--cwd" => {
                i += 1;
                cwd = args.get(i).ok_or("--cwd requires a guest path")?.clone();
            }
            "--system-services" => system_services = true,
            "--desktop" => desktop = true,
            "--trace-exec" => trace_exec = true,
            "--trace-syscalls" => {
                trace_syscalls = true;
            }
            "--" => {
                i += 1;
                break;
            }
            s if s.starts_with('-') => {
                return Err(format!("unknown option '{s}'"));
            }
            _ => break,
        }
        i += 1;
    }

    let runtime_dir = runtime_dir.ok_or("missing required --runtime <dir>")?;
    let guest_prog = if desktop {
        if i != args.len() {
            return Err("--desktop starts /sbin/launchd and takes no guest arguments".into());
        }
        if std::env::var_os("WSM_REIMS_DLL").is_none() {
            return Err("--desktop requires WSM_REIMS_DLL".into());
        }
        "/sbin/launchd".to_owned()
    } else {
        args.get(i)
            .ok_or("missing <guest_prog> (e.g. /bin/echo)")?
            .clone()
    };
    let worker = if desktop {
        wsm::session::launch_desktop(&runtime_dir)
    } else {
        wsm::session::launch_worker_with_profile(system_services)
    };
    if let Some(status) = worker.map_err(|e| e.to_string())? {
        return Ok(status);
    }
    let guest_args = if i + 1 < args.len() {
        args[i + 1..].to_vec()
    } else {
        Vec::new()
    };
    let envp = vec![
        "PATH=/usr/bin:/bin:/usr/sbin:/sbin".to_string(),
        if desktop { "HOME=/var/root" } else { "HOME=/Users/wsm" }.to_string(),
        "LANG=C".to_string(),
        "TERM=dumb".to_string(),
    ];

    let mut proc = wsm::runtime::DarwinProcess::spawn(
        &runtime_dir,
        &cwd,
        &guest_prog,
        &guest_args,
        &envp,
        false,
        trace_syscalls,
    )?;
    proc.trace_exec |= trace_exec;
    proc.run()
}

fn main() -> ExitCode {
    let args: Vec<String> = std::env::args().skip(1).collect();
    if args.is_empty() {
        return match run_demo() {
            Ok(()) => ExitCode::SUCCESS,
            Err(e) => {
                eprintln!("error: {e}");
                ExitCode::FAILURE
            }
        };
    }

    #[cfg(all(windows, target_arch = "x86_64"))]
    if args[0] == "--spawn-worker" {
        return match wsm::runtime::run_child() {
            Ok(code) => ExitCode::from(code as u8),
            Err(err) => {
                eprintln!("wsm child error: {err}");
                ExitCode::FAILURE
            }
        };
    }
    if args[0] == "run" {
        #[cfg(all(windows, target_arch = "x86_64"))]
        {
            return match run_guest_cli(&args[1..]) {
                Ok(code) => ExitCode::from((code & 0xFF) as u8),
                Err(e) => {
                    eprintln!("wsm run error: {e}");
                    ExitCode::FAILURE
                }
            };
        }
        #[cfg(not(all(windows, target_arch = "x86_64")))]
        {
            eprintln!("wsm run requires Windows x86_64");
            return ExitCode::FAILURE;
        }
    }

    eprintln!(
        "Usage:\n  wsm\n  wsm run --runtime <dir> --desktop\n  wsm run --runtime <dir> [--system-services] [--cwd <dir>] [--trace-exec] [--trace-syscalls] <guest_prog> [args...]"
    );
    ExitCode::FAILURE
}

#[test]
fn demo_exits_cleanly() {
    run_demo().unwrap();
}
