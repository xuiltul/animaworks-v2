//! Slack inbound event handling (SL1), ported from v1 `server/gateways/slack_socket.py`.
pub mod board;
pub mod client;
pub mod dedupe;
pub mod gateway;
pub mod human;
pub mod inbound;
pub mod interactive;
pub mod notification;
pub mod socket;
pub mod text;

#[cfg(test)]
mod sl2_tests;

#[cfg(test)]
mod tests;
