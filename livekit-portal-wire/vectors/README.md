# Golden vectors

`golden.json` pins Portal's wire format for the robot described in `robot.yaml`.

To check another implementation:

1. Parse `robot.yaml`.
2. For each entry in `samples`, pack `values` in the group's field order, little-endian, at each field's dtype width. For an `action` sample, write `in_reply_to_us` first as a `u64` (0 when null).
3. Compare the bytes with `payload_hex`.

`schema_id.name` is `portal/` plus the first 8 bytes of the SHA-256 of `robot.yaml`, in hex.
