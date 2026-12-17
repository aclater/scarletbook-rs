Changed
- The seek search (`locate`) no longer checks that the read it keeps for the caller holds the sector found: only the round that finds that sector keeps a read, and it is the read holding it. No change in behaviour. This removes a `cargo mutants` survivor that no test could kill (#465).
