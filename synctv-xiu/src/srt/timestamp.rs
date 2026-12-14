// The wire format is made of fixed-width integers, so the conversions below
// wrap and truncate on purpose after the ranges were checked.
#![allow(
    clippy::cast_possible_truncation,
    clippy::cast_possible_wrap,
    clippy::cast_precision_loss,
    clippy::cast_sign_loss
)]

/// Maps 32-bit wrapping timestamps onto a signed 64-bit timeline.
#[derive(Debug, Default, Clone)]
pub struct RtpTimestampExtender {
    highest: Option<i64>,
}

impl RtpTimestampExtender {
    pub fn extend(&mut self, raw: u32) -> i64 {
        let Some(highest) = self.highest else {
            let first = i64::from(raw);
            self.highest = Some(first);
            return first;
        };
        let extended = highest + i64::from(raw.wrapping_sub(highest as u32) as i32);
        if extended > highest {
            self.highest = Some(extended);
        }
        extended
    }
}
