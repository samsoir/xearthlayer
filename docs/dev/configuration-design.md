# Configuration Design

How XEarthLayer reads, checks, writes and upgrades its configuration, and the
rules for adding, changing and retiring a setting. For what each setting does,
see the user reference, [Configuration](../configuration.md).

## The file

The configuration is one INI file, `config.ini`. Its path depends on the
platform and on `XDG_CONFIG_HOME` ([Directory Layout](../directory-layout.md)).
`xearthlayer config path` prints it.

**Never construct the path.** Code asks `paths::config_file()`, or
`config::config_file_path()`, which returns the same. Every other file has its
own accessor in `paths` ([Architecture](architecture.md), "Paths").

## The parts

| File (`xearthlayer/src/config/`) | What it does |
|---|---|
| `settings.rs` | `ConfigFile` and its section structs: the settings as the program holds them. |
| `defaults.rs` | The default values. |
| `keys.rs` | `ConfigKey`, one variant per setting, named `section.key`. Reads and sets a value on a `ConfigFile` and validates it through the key's specification (the Specification Pattern: `BooleanSpec`, `IntegerRangeSpec`, `OneOfSpec` and the like). Also says whether a key applies on a platform (`applies_on`), is a secret (`is_sensitive`) or is range-checked (`is_range_checked`). |
| `parser.rs` | `parse_ini`: the file into a `ConfigFile`. The one place where INI names are mapped to fields. |
| `writer.rs` | `to_config_string`: a `ConfigFile` into commented INI. |
| `help.rs` | Help text: the one source for the `[packages]` comments in `config.ini` and for the package manager's Settings tab (#336). |
| `upgrade.rs` | `config upgrade`, and the tables of retired keys and values. |
| `file.rs` | Loading and saving. |
| `network.rs`, `texture.rs`, `size.rs` | The network level, the texture settings, and sizes such as `2GB`. |

## Reading

- **Defaults first.** A missing file reads as `ConfigFile::default()`. A file is
  overlaid on the defaults, so a key the file lacks keeps its default. A default
  must therefore be what a file without the key means: `general.layout_version`
  defaults to 0, "older than 0.5.0", on purpose, or every old file would claim
  the current layout.
- **Ranges before anything else** (#401). Every key whose specification is an
  `IntegerRangeSpec` or `FloatRangeSpec` (`ConfigKey::is_range_checked`) is held
  to its range before the file is parsed (`check_ranges`), by the rule
  `config set` applies. A value out of range is refused with the setting named.
  A retired value (below) is checked as its replacement.
  Before, a hand-edited `cache.dds_disk_ratio` of 1.5 reached code that assumed
  at most 1.0.
- **Other checks.** Keys with a fixed set of values (the provider, the
  compressor, the GPU selectors) are checked against their specification as they
  are read.
- **Retired values** (`DEPRECATED_VALUES`) are read as their replacement.
- **Moves, then folds,** once every section has been read (see "Retiring a
  setting"), so they apply wherever their lines are in the file.
- **Platforms.** A Mac reads and writes no `[gpu]` section (`applies_on`). The
  `_on(apple)` variants (`ConfigFile::load_from_on`, `save_to_on`) take the
  platform as an argument, so both are tested on either.
- **Commands never fall back to the defaults.** CLI commands load through
  `commands::common::load_config`. A file that does not parse is an error naming
  the file, never the defaults: a command acting on the defaults would use the
  wrong cache and package directories without saying so, and one that saves
  would replace every setting in the file with its default.

## Writing

`config set` checks the value against the key's specification, sets it and
saves the whole file through `to_config_string`. Saving is atomic
(`ConfigFile::save_to`, through `cache::integrity::write_atomic`): a crash
leaves the old file or the new one, never half of one.

## Upgrading

`xearthlayer config upgrade` compares the file with the current keys
(`analyze_config`) and reports:
- missing keys: current keys, for this platform, that the file lacks;
- retired keys: keys in `DEPRECATED_KEYS` that the file still has;
- unknown keys: neither current nor retired;
- retired values, folded values and moved values.

It then copies the file to `config.ini.backup.<timestamp>` and writes it again:
missing keys with their defaults, retired and unknown keys removed, values
migrated. `--dry-run` reports without writing.

## Changing the settings

### Adding a setting

1. Add the field and its default (`settings.rs`, `defaults.rs`).
2. Add the `ConfigKey` variant: its `section.key` name, how it is read and set,
   and its specification.
3. Read it in `parse_ini` and write it in `to_config_string`, with its comment.
4. Document it in [Configuration](../configuration.md).

`config upgrade` adds it to existing files with its default. No table entry is
needed.

### Retiring a setting

Remove it from `ConfigKey` and **add it to `DEPRECATED_KEYS`** in `upgrade.rs`,
so `config upgrade` removes it from users' files instead of reporting it as
unknown. Then decide what happens to its value:

- **The value no longer matters:** nothing more.
- **One of its values still changes behaviour:** add a `FoldedValue` to
  `FOLDED_VALUES`, so that value moves to the current key instead of vanishing
  with the line (#340: `prefetch.mode = disabled` became
  `prefetch.enabled = false`). A fold only ever sets its target, so it can
  narrow a setting but never undo an explicit value the other way.
- **The whole value moves to another key:** add a `MovedKey` to `MOVED_KEYS`
  (#487: `texture.gpu_device` became `gpu.devices`). The parser reads the old
  key into the new one unless the file sets the new one, and `config upgrade`
  writes and reports the move. A move may rename values on the way (`renamed`:
  `integrated` arrives as `auto`). With `into_list`, an old single value holding
  a comma is dropped, because the new key is a comma-separated list and it would
  arrive as several entries.

### Retiring a value

When a setting stays but one of its values goes, add a `DeprecatedValue` to
`DEPRECATED_VALUES`: the parser reads the old value as its replacement, and
`config upgrade` rewrites it in the file (the pre-0.5 library URL is read as the
current one).

### Narrowing a range, or adding one

Check the setting's former defaults first. A range is enforced when the file is
read, so a former default outside the new range would stop every file written
with it from loading. Make such a value a `DeprecatedValue` read as the current
default, as `prefetch.box_extent = 6.5` is (the default before #125 raised it to
7.0).
