/**
 * Official Hya Blog Cover Top-Left Brand + Retro-Futurist Typography Compositor.
 *
 * Canonical Specification (`基本规范`):
 * 1. Top-Left layout across both Mainline C (`quadtree`) and Mainline A (`crt-bayer`).
 * 2. Official `[Hya Icon + Hya]` lockup (exact vector geometry from `public/assets/hya-logo-dark.svg`).
 * 3. No category/announcement badge card (`ANNOUNCEMENT` pill omitted).
 * 4. Canonical Display Headline: `Chakra Petch` SemiBold (84px, 45° chamfered retro-futurist corners,
 *    mobile-legible, smart Latin + CJK wrapping), with optional `--title-font ndot-matrix` mode.
 * 5. Canonical Technical Subtitle: `Geist Mono` Medium (28px, PingFang SC CJK fallback).
 */

ObjC.import('AppKit');
ObjC.import('Foundation');
ObjC.import('CoreText');

function nsColor(rgb, alpha) {
  return $.NSColor.colorWithSRGBRedGreenBlueAlpha(
    rgb[0] / 255,
    rgb[1] / 255,
    rgb[2] / 255,
    alpha === undefined ? 1.0 : alpha,
  );
}

function registerBundledFonts(fontsDir) {
  var fm = $.NSFileManager.defaultManager;
  if (!fm.fileExistsAtPath(fontsDir)) return;
  var items = ObjC.deepUnwrap(fm.contentsOfDirectoryAtPathError(fontsDir, null)) || [];
  for (var i = 0; i < items.length; i++) {
    var name = String(items[i]);
    if (/\.(ttf|otf)$/i.test(name)) {
      var url = $.NSURL.fileURLWithPath(fontsDir + '/' + name);
      $.CTFontManagerRegisterFontsForURL(url, $.kCTFontManagerScopeProcess, null);
    }
  }
}

function makeFont(names, size, weight) {
  for (var i = 0; i < names.length; i++) {
    var f = $.NSFont.fontWithNameSize(names[i], size);
    if (f && !f.isNil()) return f;
  }
  return $.NSFont.systemFontOfSizeWeight(size, weight || 0.35);
}

// Exact 47 square cells (13.6x13.6) of `Hya` in `public/assets/hya-logo-dark.svg`
var HYA_LOGO_SQUARES = [
  [0,0],[60.3,0],[0,15.1],[60.3,15.1],[0,30.1],[60.3,30.1],
  [0,45.2],[15.1,45.2],[30.1,45.2],[45.2,45.2],[60.3,45.2],
  [0,60.3],[60.3,60.3],[0,75.3],[60.3,75.3],[0,90.4],[60.3,90.4],
  [90.4,30.1],[150.7,30.1],[90.4,45.2],[150.7,45.2],
  [90.4,60.3],[135.6,60.3],[150.7,60.3],
  [105.5,75.3],[120.6,75.3],[150.7,75.3],[150.7,90.4],
  [90.4,105.5],[150.7,105.5],[105.5,120.6],[120.6,120.6],[135.6,120.6],
  [195.9,30.1],[211,30.1],[226,30.1],[241.1,45.2],
  [195.9,60.3],[211,60.3],[226,60.3],[241.1,60.3],
  [180.8,75.3],[241.1,75.3],
  [195.9,90.4],[211,90.4],[226,90.4],[241.1,90.4],
];

function drawOfficialHyaLockup(leftX, topY, visualHeight, imgH, job, softShadow) {
  var scale = visualHeight / 142.0;
  var mapX = function (sx) { return leftX + (sx - 20.0) * scale; };
  var mapY = function (sy) { return imgH - (topY + (sy - 34.0) * scale); };
  var ix = function (x) { return mapX(-12.7 + x * 0.76); };
  var iy = function (y) { return mapY(7.1 + y * 0.76); };

  var shield = $.NSBezierPath.bezierPath;
  shield.moveToPoint($.NSMakePoint(ix(128), iy(64)));
  shield.curveToPointControlPoint1ControlPoint2($.NSMakePoint(ix(168), iy(75)), $.NSMakePoint(ix(143), iy(64)), $.NSMakePoint(ix(157), iy(68)));
  shield.lineToPoint($.NSMakePoint(ix(199), iy(42)));
  shield.curveToPointControlPoint1ControlPoint2($.NSMakePoint(ix(207), iy(45)), $.NSMakePoint(ix(203.6667), iy(38.0)), $.NSMakePoint(ix(206.3333), iy(39.0)));
  shield.lineToPoint($.NSMakePoint(ix(213), iy(130)));
  shield.curveToPointControlPoint1ControlPoint2($.NSMakePoint(ix(128), iy(211)), $.NSMakePoint(ix(214), iy(174)), $.NSMakePoint(ix(177), iy(211)));
  shield.curveToPointControlPoint1ControlPoint2($.NSMakePoint(ix(43), iy(130)), $.NSMakePoint(ix(79), iy(211)), $.NSMakePoint(ix(42), iy(174)));
  shield.lineToPoint($.NSMakePoint(ix(49), iy(45)));
  shield.curveToPointControlPoint1ControlPoint2($.NSMakePoint(ix(57), iy(42)), $.NSMakePoint(ix(49.6667), iy(39.0)), $.NSMakePoint(ix(52.3333), iy(38.0)));
  shield.lineToPoint($.NSMakePoint(ix(88), iy(75)));
  shield.curveToPointControlPoint1ControlPoint2($.NSMakePoint(ix(128), iy(64)), $.NSMakePoint(ix(99), iy(68)), $.NSMakePoint(ix(113), iy(64)));
  shield.closePath;

  if (softShadow) {
    $.NSGraphicsContext.saveGraphicsState;
    softShadow.set;
    nsColor(job.crestBot || [37, 137, 181], 1.0).setFill;
    shield.fill;
    $.NSGraphicsContext.restoreGraphicsState;
  }

  var grad = $.NSGradient.alloc.initWithStartingColorEndingColor(
    nsColor(job.crestTop || [140, 214, 242], 1.0),
    nsColor(job.crestBot || [37, 137, 181], 1.0),
  );
  grad.drawInBezierPathAngle(shield, -54.0);

  var innerCol = nsColor(job.crestInner || [11, 17, 27], 1.0);
  innerCol.setFill;

  var chev = $.NSBezierPath.bezierPath;
  chev.moveToPoint($.NSMakePoint(ix(66), iy(125)));
  chev.lineToPoint($.NSMakePoint(ix(75.5), iy(115.5)));
  chev.lineToPoint($.NSMakePoint(ix(100), iy(140)));
  chev.lineToPoint($.NSMakePoint(ix(75.5), iy(164.5)));
  chev.lineToPoint($.NSMakePoint(ix(66), iy(155)));
  chev.lineToPoint($.NSMakePoint(ix(81), iy(140)));
  chev.closePath;
  chev.fill;

  var under = $.NSBezierPath.bezierPath;
  under.moveToPoint($.NSMakePoint(ix(97), iy(164.5)));
  under.lineToPoint($.NSMakePoint(ix(108.5), iy(153)));
  under.lineToPoint($.NSMakePoint(ix(140.5), iy(153)));
  under.lineToPoint($.NSMakePoint(ix(129), iy(164.5)));
  under.closePath;
  under.fill;

  var rx = 16.5 * 0.76 * scale;
  var ry = 19.0 * 0.76 * scale;
  var ring = $.NSBezierPath.bezierPathWithOvalInRect($.NSMakeRect(ix(167) - rx, iy(140) - ry, rx * 2, ry * 2));
  nsColor(job.fg || [250, 250, 248], 1.0).setStroke;
  ring.setLineWidth(11.5 * 0.76 * scale);
  ring.stroke;

  $.NSGraphicsContext.saveGraphicsState;
  if (softShadow) softShadow.set;
  nsColor(job.fg || [250, 250, 248], 0.99).setFill;
  var sqSize = 13.6 * scale;
  for (var i = 0; i < HYA_LOGO_SQUARES.length; i++) {
    var cell = HYA_LOGO_SQUARES[i];
    var wx = mapX(173.2 + cell[0]);
    var wyTop = mapY(42.0 + cell[1]);
    $.NSBezierPath.fillRect($.NSMakeRect(wx, wyTop - sqSize, sqSize, sqSize));
  }
  $.NSGraphicsContext.restoreGraphicsState;
}

// Optional zero-dependency 5x7 discrete square-dot display glyphs (`--title-font ndot-matrix`)
var NDOT_GLYPHS = {
  A: ['01110','10001','10001','11111','10001','10001','10001'],
  B: ['11110','10001','10001','11110','10001','10001','11110'],
  C: ['01110','10001','10000','10000','10000','10001','01110'],
  D: ['11110','10001','10001','10001','10001','10001','11110'],
  E: ['11111','10000','10000','11110','10000','10000','11111'],
  F: ['11111','10000','10000','11110','10000','10000','10000'],
  G: ['01110','10001','10000','10111','10001','10001','01111'],
  H: ['10001','10001','10001','11111','10001','10001','10001'],
  I: ['111','010','010','010','010','010','111'],
  J: ['00111','00010','00010','00010','10010','10010','01100'],
  K: ['10001','10010','10100','11000','10100','10010','10001'],
  L: ['10000','10000','10000','10000','10000','10000','11111'],
  M: ['10001','11011','10101','10101','10001','10001','10001'],
  N: ['10001','11001','10101','10011','10001','10001','10001'],
  O: ['01110','10001','10001','10001','10001','10001','01110'],
  P: ['11110','10001','10001','11110','10000','10000','10000'],
  Q: ['01110','10001','10001','10001','10101','10010','01101'],
  R: ['11110','10001','10001','11110','10100','10010','10001'],
  S: ['01111','10000','10000','01110','00001','00001','11110'],
  T: ['11111','00100','00100','00100','00100','00100','00100'],
  U: ['10001','10001','10001','10001','10001','10001','01110'],
  V: ['10001','10001','10001','10001','10001','01010','00100'],
  W: ['10001','10001','10001','10101','10101','11011','10001'],
  X: ['10001','10001','01010','00100','01010','10001','10001'],
  Y: ['10001','10001','01010','00100','00100','00100','00100'],
  Z: ['11111','00001','00010','00100','01000','10000','11111'],
  a: ['00000','00000','01110','00001','01111','10001','01111'],
  b: ['10000','10000','11110','10001','10001','10001','11110'],
  c: ['00000','00000','01110','10001','10000','10001','01110'],
  d: ['00001','00001','01111','10001','10001','10001','01111'],
  e: ['00000','00000','01110','10001','11111','10000','01111'],
  f: ['00110','01001','01000','11110','01000','01000','01000'],
  g: ['00000','00000','01111','10001','10001','01111','00001','10001','01110'],
  h: ['10000','10000','11110','10001','10001','10001','10001'],
  i: ['10','00','11','01','01','01','11'],
  j: ['001','000','011','001','001','001','001','101','010'],
  k: ['1000','1000','1001','1010','1100','1010','1001'],
  l: ['11','01','01','01','01','01','11'],
  m: ['00000','00000','11010','10101','10101','10001','10001'],
  n: ['00000','00000','11110','10001','10001','10001','10001'],
  o: ['00000','00000','01110','10001','10001','10001','01110'],
  p: ['00000','00000','11110','10001','10001','11110','10000','10000','10000'],
  q: ['00000','00000','01111','10001','10001','01111','00001','00001','00001'],
  r: ['00000','00000','10110','11001','10000','10000','10000'],
  s: ['00000','00000','01111','10000','01110','00001','11110'],
  t: ['0100','0100','1111','0100','0100','0101','0010'],
  u: ['00000','00000','10001','10001','10001','10001','01111'],
  v: ['00000','00000','10001','10001','10001','01010','00100'],
  w: ['00000','00000','10001','10001','10101','10101','01010'],
  x: ['00000','00000','10001','01010','00100','01010','10001'],
  y: ['00000','00000','10001','10001','10011','01101','00001','10001','01110'],
  z: ['00000','00000','11111','00010','00100','01000','11111'],
  '0': ['01110','10011','10101','10101','10101','11001','01110'],
  '1': ['010','110','010','010','010','010','111'],
  '2': ['01110','10001','00001','00110','01000','10000','11111'],
  '3': ['11110','00001','00001','01110','00001','00001','11110'],
  '4': ['00010','00110','01010','10010','11111','00010','00010'],
  '5': ['11111','10000','11110','00001','00001','10001','01110'],
  '6': ['01110','10000','10000','11110','10001','10001','01110'],
  '7': ['11111','00001','00010','00100','01000','01000','01000'],
  '8': ['01110','10001','10001','01110','10001','10001','01110'],
  '9': ['01110','10001','10001','01111','00001','00001','01110'],
  '.': ['0','0','0','0','0','0','1'],
  ':': ['0','0','1','0','0','1','0'],
  '-': ['000','000','000','111','000','000','000'],
  '/': ['00001','00010','00010','00100','01000','01000','10000'],
  "'": ['1','1','0','0','0','0','0'],
  '!': ['1','1','1','1','1','0','1'],
  '?': ['01110','10001','00001','00110','00100','00000','00100'],
};

function measureNdotWord(word, pitch) {
  var cols = 0;
  for (var i = 0; i < word.length; i++) {
    var ch = word[i];
    if (ch === ' ') cols += 3;
    else if (NDOT_GLYPHS[ch]) cols += NDOT_GLYPHS[ch][0].length + (i < word.length - 1 ? 1.25 : 0);
    else return -1;
  }
  return cols * pitch;
}

function drawNdotHeadline(text, leftX, topY, maxW, imgH, fgColor, softShadow, fallbackFont) {
  var pitch = 9.2;
  var sq = 7.8;
  if (measureNdotWord(text.replace(/\n/g, ' '), pitch) < 0) {
    var wCjk = wrapLines(text, fallbackFont, -0.6, maxW);
    wCjk.attrs.setObjectForKey(fgColor, $.NSForegroundColorAttributeName);
    wCjk.attrs.setObjectForKey(softShadow, $.NSShadowAttributeName);
    var cy = topY;
    for (var k = 0; k < wCjk.lines.length; k++) {
      var ls = $(wCjk.lines[k]);
      var sz = ls.sizeWithAttributes(wCjk.attrs);
      ls.drawAtPointWithAttributes($.NSMakePoint(leftX - 2, imgH - cy - sz.height), wCjk.attrs);
      cy += sz.height - 8;
    }
    return cy;
  }

  var words = String(text).trim().split(/\s+/);
  var lines = [];
  var cur = '';
  for (var w = 0; w < words.length; w++) {
    var cand = cur ? cur + ' ' + words[w] : words[w];
    if (measureNdotWord(cand, pitch) > maxW && cur) {
      lines.push(cur);
      cur = words[w];
    } else {
      cur = cand;
    }
  }
  if (cur) lines.push(cur);

  $.NSGraphicsContext.saveGraphicsState;
  if (softShadow) softShadow.set;
  fgColor.setFill;

  var curY = topY + 6;
  for (var l = 0; l < lines.length; l++) {
    var line = lines[l];
    var cx = leftX;
    for (var i = 0; i < line.length; i++) {
      var ch = line[i];
      if (ch === ' ') {
        cx += 3.1 * pitch;
        continue;
      }
      var g = NDOT_GLYPHS[ch];
      for (var r = 0; r < g.length; r++) {
        var rowStr = g[r];
        for (var c = 0; c < rowStr.length; c++) {
          if (rowStr[c] === '1') {
            var px = cx + c * pitch;
            var pyTop = imgH - (curY + r * pitch);
            $.NSBezierPath.fillRect($.NSMakeRect(px, pyTop - sq, sq, sq));
          }
        }
      }
      cx += (g[0].length + 1.25) * pitch;
    }
    curY += 9.4 * pitch;
  }
  $.NSGraphicsContext.restoreGraphicsState;
  return curY + 2;
}

function wrapLines(text, font, kern, maxWidth) {
  var attrs = $.NSMutableDictionary.alloc.init;
  attrs.setObjectForKey(font, $.NSFontAttributeName);
  attrs.setObjectForKey($.NSNumber.numberWithDouble(kern), $.NSKernAttributeName);

  var rawParagraphs = String(text).split(/\n/);
  var lines = [];

  for (var p = 0; p < rawParagraphs.length; p++) {
    var tokens = rawParagraphs[p].match(/[A-Za-z0-9_.'/-]+|\s+|[\u4e00-\u9fff\u3000-\u303f\uff00-\uffef]|./g) || [];
    var cur = '';
    for (var i = 0; i < tokens.length; i++) {
      var tok = tokens[i];
      if (!cur && /^\s+$/.test(tok)) continue;
      var cand = cur + tok;
      var w = $(cand).sizeWithAttributes(attrs).width;
      if (w > maxWidth && cur.trim().length > 0) {
        lines.push(cur.trim());
        cur = /^\s+$/.test(tok) ? '' : tok;
      } else {
        cur = cand;
      }
    }
    if (cur.trim().length > 0) lines.push(cur.trim());
  }
  return { lines: lines, attrs: attrs };
}

function makeSoftShadow(rgb, alpha, blur) {
  var sh = $.NSShadow.alloc.init;
  sh.setShadowColor(nsColor(rgb || [8, 16, 26], alpha));
  sh.setShadowBlurRadius(blur);
  sh.setShadowOffset($.NSMakeSize(0, -1.5));
  return sh;
}

function run(argv) {
  var manifestPath = argv[0];
  var scriptDir = argv[1] || '';
  if (scriptDir) {
    registerBundledFonts(scriptDir + '/fonts');
  }

  var jsonStr = ObjC.unwrap($.NSString.stringWithContentsOfFileEncodingError(manifestPath, $.NSUTF8StringEncoding, null));
  var jobs = JSON.parse(jsonStr);

  // Canonical T3 Display Headline: Chakra Petch SemiBold (84px)
  var chakraFont = makeFont(['ChakraPetch-SemiBold', 'ChakraPetch-Bold', 'PingFangSC-Semibold'], 84.0, 0.4);
  // Canonical Technical Monospace Subtitle: Geist Mono Medium (28px, PingFang SC CJK fallback)
  var subFont = makeFont(['GeistMono-Medium', 'SFMono-Medium', 'Menlo-Regular', 'PingFangSC-Medium'], 28.0, 0.25);

  for (var idx = 0; idx < jobs.length; idx++) {
    var job = jobs[idx];
    var data = $.NSData.dataWithContentsOfFile(job.path);
    var rep = $.NSBitmapImageRep.imageRepWithData(data);
    var w = rep.pixelsWide;
    var h = rep.pixelsHigh;

    var outRep = $.NSBitmapImageRep.alloc.initWithBitmapDataPlanesPixelsWidePixelsHighBitsPerSampleSamplesPerPixelHasAlphaIsPlanarColorSpaceNameBytesPerRowBitsPerPixel(
      null, w, h, 8, 4, true, false, $.NSCalibratedRGBColorSpace, 0, 0,
    );

    var ctx = $.NSGraphicsContext.graphicsContextWithBitmapImageRep(outRep);
    $.NSGraphicsContext.saveGraphicsState;
    $.NSGraphicsContext.setCurrentContext(ctx);
    ctx.setShouldAntialias(true);

    rep.drawInRect($.NSMakeRect(0, 0, w, h));

    var padX = job.x || 72;
    var topY = job.y || 64;
    var fgMain = nsColor(job.fg, 0.99);
    var fgSub = nsColor(job.fg, 0.88);
    var softShadow = makeSoftShadow(job.crestInner || [8, 16, 26], 0.28, 14.0);

    // 1. Top-Left Official `[Hya Icon] Hya` Lockup (62px visual height)
    var lockupH = 62;
    drawOfficialHyaLockup(padX, topY, lockupH, h, job, softShadow);

    // 2. Canonical T3 Retro-Futurist Display Headline (`Chakra Petch` SemiBold, or optional `ndot-matrix`)
    var titleTop = topY + lockupH + 26;
    var maxW = w - padX * 2;
    var titleText = job.title || 'Hya is Open Source';
    var styleKey = String(job.titleFont || 'chakra-mech').toLowerCase();
    var curY = titleTop;

    if (styleKey === 'ndot-matrix' || styleKey === 'ndot' || styleKey === 'matrix') {
      curY = drawNdotHeadline(titleText, padX, titleTop, maxW, h, fgMain, softShadow, chakraFont);
    } else {
      var wrapped = wrapLines(titleText, chakraFont, -0.8, maxW);
      wrapped.attrs.setObjectForKey(fgMain, $.NSForegroundColorAttributeName);
      wrapped.attrs.setObjectForKey(softShadow, $.NSShadowAttributeName);
      for (var l = 0; l < wrapped.lines.length; l++) {
        var lineStr = $(wrapped.lines[l]);
        var sz = lineStr.sizeWithAttributes(wrapped.attrs);
        lineStr.drawAtPointWithAttributes($.NSMakePoint(padX - 2, h - curY - sz.height), wrapped.attrs);
        curY += sz.height - 10;
      }
    }

    // 3. Technical Monospace Subtitle (`Geist Mono` Medium + PingFang SC fallback)
    if (job.subtitle) {
      var wrappedSub = wrapLines(job.subtitle, subFont, -0.3, maxW);
      wrappedSub.attrs.setObjectForKey(fgSub, $.NSForegroundColorAttributeName);
      wrappedSub.attrs.setObjectForKey(softShadow, $.NSShadowAttributeName);
      var subY = curY + 12;
      for (var sl = 0; sl < wrappedSub.lines.length; sl++) {
        var subLine = $(wrappedSub.lines[sl]);
        var subSz = subLine.sizeWithAttributes(wrappedSub.attrs);
        subLine.drawAtPointWithAttributes($.NSMakePoint(padX, h - subY - subSz.height), wrappedSub.attrs);
        subY += subSz.height + 4;
      }
    }

    $.NSGraphicsContext.restoreGraphicsState;

    var pngData = outRep.representationUsingTypeProperties($.NSBitmapImageFileTypePNG, $.NSDictionary.dictionary);
    pngData.writeToFileAtomically(job.path, true);
  }
  return 'Composited ' + jobs.length + ' covers';
}
