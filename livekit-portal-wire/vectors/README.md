# Golden vectors

`golden.json` pins Portal's wire format for the robot described in `robot.yaml`.

To check another implementation:

1. Parse `robot.yaml`.
2. For each entry in `samples`, pack `values` in the group's field order, little-endian, at each field's dtype width. For an `action` sample, write `in_reply_to_ts_us` first as a `u64` (0 when null).
3. Compare the bytes with `payload_hex`.

`schema_id.name` is `portal/` plus the first 8 bytes of the SHA-256 of `robot.yaml`, in hex.

The rest:

- `robot.yaml` is `robot.written.yaml` as stored, with `declared_rpcs` appended: a blank line, `# Added by Portal from the robot's code.`, `rpcs:`, then one line `  - <compact JSON>` per RPC.
- `encoded`: a value that does not fit its dtype, the bytes written, whether Portal reports it clamped, and what it reads back as. `NaN` and the infinities are the strings `"NaN"`, `"inf"` and `"-inf"`.
- `bools`: a `bool` byte and the value it reads as, `null` when it is refused. Only 0 and 1 are read.
- `flat`: a schema of bare fields, which form one group named `default`.
- `participant`: an operator's or observer's `meta` and RPCs, the schema Portal stores for it, and that schema's name.
