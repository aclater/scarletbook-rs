Changed
- `AreaIndex::from_bytes` sets the loaded index's inline budget in one place, at the end, where it is bounded by the caller's maximum; it no longer sets it first to the saved value as well. No change in behaviour: nothing read it in between. This removes a `cargo mutants` survivor that no test could kill (#465).
