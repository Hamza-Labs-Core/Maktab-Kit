# Alexandria-UI.ttf

`Alexandria-UI.ttf` is Alexandria (variable, wght 100–900, SIL OFL 1.1, no Reserved Font Name;
https://github.com/Gue3bara/Alexandria) with only its vertical metrics changed:

- hhea ascender / OS/2 sTypoAscender: 968 → 1100
- hhea descender / OS/2 sTypoDescender: −251 → −600
- line gap: 0; OS/2 usWin* widened to cover all glyphs.

Why: Slint's software renderer (1.19.x) clips every glyph to its Text element's box, which is
sized from these metrics. Upstream Alexandria draws Arabic final/isolated yeh dots down to −600
and stacked marks (shadda + tanween) up to ~1195, so with the upstream metrics the dots of ي
and top marks were cut off in the apps. Glyph outlines are unchanged.
