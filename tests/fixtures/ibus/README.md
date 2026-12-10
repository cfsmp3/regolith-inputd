IBus component files and engine lists, copied unchanged from the packages
below, for the component reading tests in `src/ibus_engines.rs`. The
`*-engines.xml` files are what a component's `<engines exec="…">` command
printed.

| File | Package | Notes |
| --- | --- | --- |
| `ubuntu-26.04/hangul.xml` | ibus-hangul 1.5.5-3 | engines spelled out, character references |
| `ubuntu-26.04/sunpinyin.xml` | ibus-sunpinyin 2.0.3+git20210228-1build3 | XML declaration with backslash-escaped quotes |
| `ubuntu-26.04/keyman.xml` | ibus-keyman 18.0.248-1 | `exec` command, observed paths |
| `ubuntu-26.04/libpinyin-engines.xml` | ibus-libpinyin 1.16.5-2 | `ibus-engine-libpinyin --xml` |
| `ubuntu-26.04/mozc-engines.xml` | ibus-mozc 2.29.5160.102+dfsg-1.4ubuntu5 | `ibus-engine-mozc --xml` |
| `fedora-44/org.freedesktop.cangjie.ibus.Cangjie.xml` | ibus-cangjie 2.5.0-13.fc44 | comment before the XML declaration |
| `fedora-44/cangjie-engines.xml` | ibus-cangjie 2.5.0-13.fc44 | `ibus-engine-cangjie --engines-info cangjie` |
| `fedora-44/anthy-engines.xml` | ibus-anthy 1.5.18-2.fc44 | `ibus-engine-anthy --xml` |
