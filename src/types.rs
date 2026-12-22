/// One device's live readings. `None` means "no trustworthy value": it is
/// shown as a dash, never as 0 and never as the previous value.
#[derive(Clone, Copy, Debug, Default, PartialEq)]
pub struct Reading {
    /// Degrees Celsius.
    pub temp: Option<f32>,
    /// Percent, 0..=100.
    pub load: Option<f32>,
}

#[derive(Clone, Copy, Debug, Default, PartialEq)]
pub struct Snapshot {
    pub cpu: Reading,
    pub gpu: Reading,
    pub ram: Reading,
}

/// Rejects readings no working sensor produces (a dead one reports 0, 255, ...).
pub fn plausible_temp(t: f32) -> Option<f32> {
    (t > 0.0 && t < 130.0).then_some(t)
}
