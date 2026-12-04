// Copyright 2026 The Gdrox Contributors
// SPDX-License-Identifier: Apache-2.0
//
// Licensed under the Apache License, Version 2.0 (the "License");
// you may not use this file except in compliance with the License.
// You may obtain a copy of the License at
//
//     http://www.apache.org/licenses/LICENSE-2.0
//
// Unless required by applicable law or agreed to in writing, software
// distributed under the License is distributed on an "AS IS" BASIS,
// WITHOUT WARRANTIES OR CONDITIONS OF ANY KIND, either express or implied.
// See the License for the specific language governing permissions and
// limitations under the License.

//! Deterministic simulator for Gdrox: in-memory [`SimFs`] and [`SimRemote`] with
//! scripted faults (crash points, disk full, swap races, throttling, auth revocation,
//! unmounted volumes, and partial listings).

pub mod sim_fs;
pub mod sim_remote;

pub use sim_fs::{SimFs, sha256_hex};
pub use sim_remote::{RemoteErrorKind, SimRemote};
