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

/** The variant names of the Rust `PortalError`. */
export type PortalErrorKind =
  | 'Room'
  | 'AlreadyConnected'
  | 'NotConnected'
  | 'NoRobot'
  | 'NoPeer'
  | 'NoParticipant'
  | 'AmbiguousPeer'
  | 'Schema'
  | 'SchemaFile'
  | 'NoTelemetrySchema'
  | 'UnknownGroup'
  | 'UnknownField'
  | 'MissingFields'
  | 'UnknownView'
  | 'InvalidView'
  | 'UnknownVideo'
  | 'WrongFrameSize'
  | 'InvalidFrameDimensions'
  | 'WrongRole'
  | 'DtypeMismatch'
  | 'InvalidKeypoint'
  | 'RpcAfterConnect'
  | 'InvalidRpc'
  | 'Rpc'
  | 'TimeSyncTimeout';

/**
 * Every error Portal throws. `kind` names the Rust `PortalError` variant; an
 * `Rpc` error carries the `code` and `data` the call was answered with.
 */
export class PortalError extends Error {
  readonly kind: PortalErrorKind;
  readonly code?: number;
  readonly data?: string | null;

  constructor(kind: PortalErrorKind, message: string, rpc?: { code: number; data: string | null }) {
    super(message);
    this.name = 'PortalError';
    this.kind = kind;
    if (rpc) {
      this.code = rpc.code;
      this.data = rpc.data;
    }
  }

  /** The wasm core throws plain `Error`s named `PortalError`, with a `kind`: they are instances too. */
  static [Symbol.hasInstance](e: unknown): boolean {
    return e instanceof Error && e.name === 'PortalError' && typeof (e as { kind?: unknown }).kind === 'string';
  }
}

export const notConnected = () => new PortalError('NotConnected', 'not connected');
