// Copyright 2026 LiveKit, Inc.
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

use std::future::Future;
use std::pin::Pin;
use std::sync::Arc;
use std::time::Duration;

use crate::io::RPC_UNSUPPORTED_METHOD;

#[derive(Debug, Clone)]
pub struct RpcInvocationData {
    pub request_id: String,
    pub caller_identity: String,
    pub payload: String,
    pub response_timeout: Duration,
}

/// Codes 1001–1999 are LiveKit's built-in transport errors; application codes go outside that
/// range.
#[derive(Debug, Clone)]
pub struct RpcError {
    pub code: u32,
    pub message: String,
    pub data: Option<String>,
}

impl RpcError {
    pub fn new(code: u32, message: impl Into<String>, data: Option<String>) -> Self {
        Self { code, message: message.into(), data }
    }

    pub(crate) fn unsupported_method() -> Self {
        Self::new(RPC_UNSUPPORTED_METHOD, "Method not supported at destination", None)
    }
}

impl std::fmt::Display for RpcError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(f, "rpc error {}: {}", self.code, self.message)
    }
}

impl std::error::Error for RpcError {}

pub type RpcHandlerFuture =
    Pin<Box<dyn Future<Output = Result<String, RpcError>> + Send + 'static>>;

pub type RpcHandler = Arc<dyn Fn(RpcInvocationData) -> RpcHandlerFuture + Send + Sync + 'static>;
