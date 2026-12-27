// SPDX-FileCopyrightText: 2026 The Pion community <https://pion.ly>
// SPDX-License-Identifier: MIT

use std::fmt;

use crate::Usage;

/// AIMD rate-control state.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub enum State {
    #[default]
    Increase,
    Decrease,
    Hold,
}

impl State {
    /// Transitions the rate-control state on the observed path [`Usage`].
    pub const fn transition(self, usage: Usage) -> Self {
        match (self, usage) {
            (Self::Hold | Self::Increase, Usage::Over) => Self::Decrease,
            (Self::Hold | Self::Increase, Usage::Normal) => Self::Increase,
            (Self::Hold | Self::Increase, Usage::Under) => Self::Hold,
            (Self::Decrease, Usage::Over) => Self::Decrease,
            (Self::Decrease, Usage::Normal | Usage::Under) => Self::Hold,
        }
    }
}

impl fmt::Display for State {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(match self {
            Self::Increase => "increase",
            Self::Decrease => "decrease",
            Self::Hold => "hold",
        })
    }
}
