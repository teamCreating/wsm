use super::{DarwinProcess, StepExit};
use std::collections::HashMap;
use std::fs::File;
use std::io::{BufWriter, Write};
use std::path::PathBuf;
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

type Key = (&'static str, i32, u64);

pub(super) struct Sampler {
    out: BufWriter<File>,
    next_sample: Instant,
    interval: Instant,
    times: HashMap<Key, (u64, Duration)>,
}

impl Sampler {
    pub(super) fn start(process: &DarwinProcess) -> Option<Self> {
        let dir = PathBuf::from(std::env::var_os("WSM_BOOT_DIAGNOSTICS_DIR")?);
        let path = &process.loaded.canonical_exe_path;
        let name = path.rsplit('/').next()?;
        if !name.contains("WebKit") && !matches!(name, "Safari" | "Language Chooser" | "Setup Assistant" | "SetupAssistantSpringboard" | "mbsystemadministration" | "diskimagescontroller" | "diskarbitrationd" | "diskimagesiod" | "analyticsd" | "Finder" | "Calculator" | "coreauthd" | "biometrickitd" | "bluetoothd" | "corebrightnessd" | "airportd" | "wifid" | "appleeventsd" | "opendirectoryd" | "init_featureflags" | "VTDecoderXPCService" | "clocksyncd" | "dirhelper" | "tccd" | "distnoted" | "coreaudiod" | "powerd" | "runningboardd" | "trustd" | "authd" | "securityd" | "secinitd" | "configd" | "notifyd" | "launchd" | "logind" | "WindowServer" | "loginwindow" | "SecurityAgent" | "lsd" | "launchservicesd" | "storagekitd" | "coreservicesd") {
            return None;
        }
        let guest_pid = process.ipc.pid();
        let host_pid = std::process::id();
        let file = match File::create(dir.join(format!("{name}-{guest_pid}-{host_pid}.tsv"))) {
            Ok(file) => file,
            Err(error) => {
                eprintln!("boot diagnostics: cannot profile {name}: {error}");
                return None;
            }
        };
        let mut out = BufWriter::new(file);
        writeln!(out, "start\t{}\t{guest_pid}\t{host_pid}\t{path}", unix_us()).ok()?;
        out.flush().ok()?;
        let now = Instant::now();
        Some(Self { out, next_sample: now, interval: now, times: HashMap::new() })
    }

    pub(super) fn sample(&mut self, process: &DarwinProcess, step: &StepExit) {
        let now = Instant::now();
        if now < self.next_sample {
            return;
        }
        self.next_sample = now + Duration::from_millis(187);
        let num = if matches!(step, StepExit::Svc(_)) {
            process.ctx.x[16] as i32
        } else {
            i32::MIN
        };
        let bt = process.guest_backtrace();
        let parents = bt.lines().filter_map(|line| line.split_once("lr=").and_then(|(_, frame)| frame.split_whitespace().next())).collect::<Vec<_>>().join(",");
        let wall = unix_us();
        let _ = writeln!(self.out, "stack\t{wall}\t{num}\t{:#x}\t{:#x}\t{parents}", process.ctx.pc, process.ctx.x[30]);
        for (id, ctx) in process.threads.diagnostic_contexts() {
            let mut fp = ctx.x[29];
            let mut frames = vec![];
            for _ in 0..16 {
                if !(crate::vm::GUEST_VA_MIN..crate::vm::GUEST_VA_MAX).contains(&fp) || fp & 7 != 0 {break;}
                let (Some(n),Some(lr))=(process.vm.read_u64(fp),process.vm.read_u64(fp+8)) else {break;};
                frames.push(format!("{lr:#x}"));
                if n<=fp || n-fp>0x10_0000 {break;}
                fp=n;
            }
            let _=writeln!(self.out,"t{id}\t{wall}\t{}\t{:#x}\t{:#x}\t{}",ctx.x[16] as i32,ctx.pc,ctx.x[30],frames.join(","));
        }
        let _=self.out.flush();
        let elapsed = now - self.interval;
        if elapsed < Duration::from_secs(4) {
            return;
        }
        let mut times: Vec<_> = self.times.drain().collect();
        times.sort_unstable_by_key(|&(_, (_, span))| std::cmp::Reverse(span));
        for ((kind, code, detail), (calls, span)) in times.into_iter().take(16) {
            let _ = writeln!(self.out, "interval\t{wall}\t{}\t{kind}\t{code}\t{detail}\t{calls}\t{}", elapsed.as_micros(), span.as_micros());
        }
        let _ = self.out.flush();
        self.interval = now;
    }

    pub(super) fn syscall<T>(&mut self, num: i32, detail: u64, f: impl FnOnce() -> T) -> T {
        self.measure(("svc", num, detail), f)
    }

    fn measure<T>(&mut self, key: Key, f: impl FnOnce() -> T) -> T {
        let start = Instant::now();
        let result = f();
        let cost = start.elapsed();
        let row = self.times.entry(key).or_default();
        row.0 += 1;
        row.1 += cost;
        if cost > Duration::from_millis(250) {
            let (kind, code, detail) = key;
            let _ = writeln!(self.out, "long\t{}\t{kind}\t{code}\t{detail}\t{}", unix_us(), cost.as_micros());
        }
        result
    }
}

pub(super) fn measure<T>(s: &mut Option<Sampler>, stage: &'static str, f: impl FnOnce() -> T) -> T {
    if let Some(sampler) = s {
        sampler.measure((stage, 0, 0), f)
    } else {
        f()
    }
}

fn unix_us() -> u128 {
    SystemTime::now().duration_since(UNIX_EPOCH).unwrap().as_micros()
}
