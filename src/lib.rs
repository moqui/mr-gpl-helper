/*
 * This file is part of mr-gpl-helper.
 *
 * mr-gpl-helper is free software: you can redistribute it and/or modify it under the terms of the GNU General Public
 * License as published by the Free Software Foundation, version 3.
 *
 * mr-gpl-helper is distributed in the hope that it will be useful, but WITHOUT ANY WARRANTY; without even the implied
 * warranty of MERCHANTABILITY or FITNESS FOR A PARTICULAR PURPOSE. See the GNU General Public License for more details.
 *
 * You should have received a copy of the GNU General Public License along with mr-gpl-helper. If not, see
 * <https://www.gnu.org/licenses/>.
 */

//! mr-gpl-helper: helper programs for mr-moqui that carry GPL and similarly licensed dependencies, which mr-moqui
//! (CC0) never links. mr-moqui starts a helper as a process of its own and speaks JSON lines to it over standard
//! input and output; standard error is the helper's log.
//!
//! - [`meshtastic`]: a radio running Meshtastic, for Chat's Mesh (mr-moqui's plans/archive/Chat-Mesh.md §4.9).
//! - `media` (feature `media`, or `system-ffmpeg`): FFmpeg for probing, thumbnails and transcoding (mr-moqui's
//!   plans/Media.md §2.2).
//! - [`log`]: the bounded log on standard error.

pub mod log;
#[cfg(feature = "ffmpeg")]
pub mod media;
pub mod meshtastic;
