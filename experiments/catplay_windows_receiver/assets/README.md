# CatPlay application icon

Original approved flat SVG masters. The micro design is used at 16–48 px,
the full master at 64–256 px. The ICO includes nine independent PNG frames;
no gradient, no external art. Regenerate using `python3 build-icons.py`
on Linux with librsvg, Cairo and GLib installed. Antialiasing and PNG bytes
can vary by renderer version; commit the regenerated ICO alongside source.
MSVC builds embed resource group 101; no separate icon file is needed at runtime.
Tray remains unchanged except for the new icon, pending a separate UX decision.
