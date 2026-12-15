# 0.66.2

## Large tool results

- **Keep the relevant part of a long result (#512).** When the model has the standard `read` tool, Hya shortens foreground `bash` results and text-only MCP results larger than 4 KiB. It ranks lines using the current request, diagnostic markers and unusual lines; for JSON arrays it selects rows with rare field values. The model receives these excerpts in source order with the original byte count and an `artifact://` handle. The original output stays in the worktree. Bash results keep the exit status or timeout notice. Results above 16 MiB still use the previous head and tail view.
- **Search stored results (#512).** Read `artifact://ID?search=words`, up to four IDs as `artifact://A,B?search=words`, or `artifact://recent?search=words` for recent ranked results in the current transcript. See [ranked tool results](https://github.com/chrono-foundry/hya/blob/v0.66.2/docs/reference/tools-and-bundles.md#ranked-tool-results-and-artifact-search).

## Performance

- **Lower peak memory (#513).** Bundle verification reads stored blobs incrementally, and image reads check PNGs by scanline. Grep searches with large ignore lists avoid repeated work. Provider streams copy less data and coalesce compatible text fragments.
