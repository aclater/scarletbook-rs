Changed
- More unit tests of the seek index, for mutants that `cargo mutants` found surviving: a sector's first frame record past one minute, `AreaIndex` equality with other checkpoints, a confirmation kept again with another digest, thinning hints from frame 0, and the next unmarked boundary past a marked run. Tests only; the library is unchanged (#465).
