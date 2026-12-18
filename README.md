# fe: find everything

Fe is iron, the stuff rust is made of. It finds files.

A fast `find` replacement for Linux, inspired by voidtools Everything. On ext4 it reads
inode tables and directory blocks straight from the block device. It keeps an mmap'd
on-disk index up to date by following the jbd2 journal, so no daemon is needed. Other
filesystems fall back to a parallel `getdents` walk.

```
fe <name|glob|path>
fe /path <name> [-r] [-a]
```

- [USAGE.md](USAGE.md): user guide and examples
- [PLAN.md](PLAN.md): design notes

Crates: `ext4` (on-disk parser, no dependencies), `ext4scan` (proof-of-concept dumper),
`fe` (the CLI). Tests: `tests/oracle.sh` and `tests/e2e.sh` (ext4 images,
compared against `find`).
