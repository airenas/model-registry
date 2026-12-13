# model-registry

A lightweight, Rust-powered CLI for managing, versioning ML models.

## Manual metadata repair

Use `mr -b <bucket> edit` to edit the bucket's `models.json`, or
`mr -b <bucket> edit <model>` to edit that model's `versions.json`. The global
`-g/--group` option applies to the model name; the bucket index is always at
the bucket root.

The command downloads the existing file and opens it in Vim while holding the
corresponding registry lock. Save and quit Vim to upload changes; quit without
saving to leave the object unchanged. No JSON or registry consistency validation
is performed, so check manual changes carefully. If Vim or the upload fails,
the command reports the path of a retained local copy for recovery.

## Hot-reload sample

The `mr-simple-test` example loads `model.onnx.json` from a model version. The file
must contain non-empty UTF-8 text, for example:

```json
{"message":"hello from v1"}
```

Run it with AWS credentials configured and an existing model/tag:

```sh
cargo run --bin mr-simple-test -- <bucket> <model> <tag> [interval-secs] [cache-dir] [flush-secs]
```

It prints the active version and file contents and creates a sample prediction
every 30 seconds. Predictions are buffered in memory and uploaded as JSONL under
`predictions/` in the same bucket at the elapsed `flush-secs` interval. The
default is 3600 seconds (hourly); use 86400 for daily, or a smaller value for a
quick test. The timer starts when the logger starts, not at a wall-clock boundary.

Each record includes the model name, active version, input and output. The
configured credentials need permission to write objects there. Failed uploads
are logged and retained in memory for retry while the sample is running. Buffered
predictions are lost if the process exits before they are uploaded.

To test a reload, push another version containing an updated `model.onnx.json`,
then move the tag while the sample is running:

```sh
cargo run --bin mr -- -b <bucket> tag <model>:<new-version> <tag>
```

The sample should print the new version and message after the next polling interval.
