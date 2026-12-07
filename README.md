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

The `mr-simple-test` example loads `model.json` from a model version. The file should
contain a non-empty `message` field, for example:

```json
{"message":"hello from v1"}
```

Run it with AWS credentials configured and an existing model/tag:

```sh
cargo run --bin mr-simple-test -- <bucket> <model> <tag> [interval-secs] [cache-dir]
```

It prints the active version and message. To test a reload, push another version
containing an updated `model.json`, then move the tag while the sample is running:

```sh
cargo run --bin mr -- tag <model>:<new-version> <tag>
```

The sample should print the new version and message after the next polling interval.
