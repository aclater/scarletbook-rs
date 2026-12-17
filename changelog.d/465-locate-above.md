Changed
- The seek search (`locate`) notes the first frame record at or past the frame sought without also checking that one below it was found: one noted before is reset by the next record below it, or never read. No change in behaviour. This removes a `cargo mutants` survivor that no test could kill (#465).
