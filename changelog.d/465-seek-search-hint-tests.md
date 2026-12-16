Changed
- More unit tests of the seek index, for mutants that `cargo mutants` found surviving: the cap on queued seek events, the end of the read a seek hint gives at the larger of the local and average densities, and the search for a frame's sector pinned read by read where the bit rate rises, from intervals that begin at sector 0 and past it. Tests only; the library is unchanged (#465).
