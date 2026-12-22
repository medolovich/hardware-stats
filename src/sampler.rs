//! The one background thread that reads every sensor.

use crate::{cpu::Cpu, gpu::Gpu, ram::Ram, types::Snapshot};
use std::sync::mpsc::{Receiver, RecvTimeoutError, Sender, channel};
use std::time::{Duration, Instant};

pub enum Command {
    Interval(Duration),
    DimmTemps(bool),
    /// Stop reading while nobody can see the overlay; false resumes.
    Pause(bool),
    /// Look again for the main GPU: after devices or displays changed.
    RecheckGpu,
    /// Reopen all sensors: after resume from sleep or a driver installation.
    Reopen,
}

/// Calls `publish` on the sampler thread right after each round of reads, so
/// what is shown is as fresh as the read itself.
pub fn start(interval: Duration, dimm_temps: bool, publish: impl Fn(Snapshot) + Send + 'static) -> Sender<Command> {
    let (tx, rx) = channel();
    std::thread::Builder::new()
        .name("sensors".into())
        .stack_size(256 * 1024)
        .spawn(move || run(interval, dimm_temps, rx, publish))
        .expect("cannot start the sensor thread");
    tx
}

struct Sensors {
    cpu: Cpu,
    gpu: Gpu,
    ram: Ram,
}

impl Sensors {
    fn open(dimm_temps: bool) -> Self {
        let mut ram = Ram::new();
        ram.set_dimm_temps(dimm_temps);
        Self { cpu: Cpu::new(), gpu: Gpu::new(), ram }
    }

    fn sample(&mut self) -> Snapshot {
        Snapshot { cpu: self.cpu.sample(), gpu: self.gpu.sample(), ram: self.ram.sample() }
    }
}

fn run(mut interval: Duration, mut dimm_temps: bool, rx: Receiver<Command>, publish: impl Fn(Snapshot)) {
    let mut sensors = Sensors::open(dimm_temps);
    let mut next = Instant::now();
    let mut paused = false;
    loop {
        publish(sensors.sample());
        // Keep a steady cadence, but never try to catch up after a stall or sleep.
        next = (next + interval).max(Instant::now());
        loop {
            let command = if paused {
                rx.recv().map_err(|_| RecvTimeoutError::Disconnected)
            } else {
                rx.recv_timeout(next.saturating_duration_since(Instant::now()))
            };
            match command {
                Err(RecvTimeoutError::Timeout) => break,
                Err(RecvTimeoutError::Disconnected) => return,
                Ok(Command::Interval(i)) => {
                    interval = i;
                    next = Instant::now() + i;
                }
                Ok(Command::DimmTemps(on)) => {
                    dimm_temps = on;
                    sensors.ram.set_dimm_temps(on);
                }
                Ok(Command::Pause(on)) => {
                    if paused && !on {
                        // Loads are differences between samples: restart the
                        // window so the first one doesn't average the pause.
                        sensors.sample();
                        next = Instant::now() + Duration::from_millis(250);
                    }
                    paused = on;
                }
                Ok(Command::RecheckGpu) => sensors.gpu.recheck(),
                Ok(Command::Reopen) => {
                    drop(sensors);
                    sensors = Sensors::open(dimm_temps);
                }
            }
        }
    }
}

/// Text for the diagnostics file: which source feeds each number, and
/// `rounds` one-second samples to compare against other tools. The DIMMs are
/// touched only if the user has agreed to that (`dimm_temps`).
pub fn diagnostics(rounds: u32, dimm_temps: bool) -> String {
    let mut s = Sensors::open(dimm_temps);
    s.sample(); // loads are differences between two samples
    let mut out = String::new();
    let mut samples = String::new();
    for _ in 0..rounds {
        std::thread::sleep(Duration::from_secs(1));
        let t = Instant::now();
        let snap = s.sample();
        samples += &format!("{snap:?} read in {:?}\r\n", t.elapsed());
    }
    for (name, text) in [("CPU", s.cpu.describe()), ("GPU", s.gpu.describe()), ("RAM", s.ram.describe())] {
        out += &format!("== {name}\r\n{}\r\n\r\n", text.trim_end());
    }
    out + "== Samples\r\n" + &samples
}
