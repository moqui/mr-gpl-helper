# mr-gpl-helper Release Notes

## Release 0.1.0 - Not Yet Released

mr-gpl-helper 0.1.0 is the first release of the helper programs that carry mr-moqui's GPL dependencies, released with
[MR Moqui 0.1.0](https://github.com/moqui/mr-moqui/blob/master/ReleaseNotes.md): one executable, `moqui-gpl-helper`,
that mr-moqui starts as a separate process and never links, with a subcommand for a radio running Meshtastic and one
for media through FFmpeg.

What this release includes is recorded in these files:

- [README.md](README.md): the helpers, the GPL boundary, installing it, and building and testing it
- [docs/meshtastic-facts.md](docs/meshtastic-facts.md): what the Meshtastic helper rests on, read from the firmware's
  source and not yet checked with a radio
- mr-moqui's [Mesh-Helper](https://github.com/moqui/mr-moqui/blob/master/docs/interfaces/Mesh-Helper.md) and
  [Media-Helper](https://github.com/moqui/mr-moqui/blob/master/docs/interfaces/Media-Helper.md): the protocols between
  mr-moqui and each helper
- [LICENSE](LICENSE): GPL-3.0, for this repository and every binary built from it
