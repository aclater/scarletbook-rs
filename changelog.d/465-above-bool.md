Changed
- The seek search (`locate`) keeps only whether a frame record at or past the frame sought follows the last one below it, as a flag, not which record that is: only whether there is one was ever read. No change in behaviour. This removes a `cargo mutants` survivor that no test could kill (#465).
