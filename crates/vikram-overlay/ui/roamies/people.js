// The desktop, notch and look pickers use vector portraits. The LED grid keeps its cell artwork.
// The bodies are pixel art, one per size (default, small, cursor). Rows are the left half up to and including
// the centre column and are mirrored; a row as wide as the whole sprite is used as written (for what isn't
// symmetrical, like a side parting). Letters are levels of the LED palette, 0 darkest to 4 brightest:
//   h hair (1)  H hair shine (2)  s skin (3)  z skin shade (2)  c cloth (2)  C cloth shade (1)  k cloth light (3)
//   w white (4)  t/T hair that swings (1/2)  0-4 that level.  The face (eyes, brows, mouth) is drawn over it.
// over is drawn over the face (Rita's glasses): [row, column, levels, mirrored too]. mouths replaces the shared
// mouths for that size.
(() => {
  const R = window.Roamie;
  const clamp = (v, a, b) => (v < a ? a : v > b ? b : v);
  const LV = { h: 1, H: 2, s: 3, S: 4, z: 2, c: 2, C: 1, k: 3, w: 4, t: 1, T: 2, 0: 0, 1: 1, 2: 2, 3: 3, 4: 4 };
  const SWING = new Set(['t', 'T']);

  // eye: the viewer's-right eye's inner column (from the centre) and top row; mouth: its row; cy: the row of the
  // body point; fade: rows at the bottom that fade out.
  const ART = {
    anime: {
      L: {
        w: 29, cy: 14, fade: 5, eye: [2, 12], mouth: 18, blush: [6, 17], tail: [5, 27],
        patch: [[0, 14, 'hh'], [1, 14, 'h']],
        rows: [
          '...............', '...............', '..........hhhhh', '.......hhhHHHHH', '...ww.hhHHhhhhh', '..wwwwhhhhhhhhh',
          '..twwwhhhhhhhhh', '.ttthhhhhhhhhhh', '.ttthhhhhhhhhhh', 'tttthhhhhshhhhh', 'tttthhhhssshhhh', 'ttTthhhssssshhs',
          'ttTthhsssssssss', 'ttTthhsssssssss', 'ttTthhsssssssss', 'ttTt.hsssssssss', 'ttTt.hsssssssss', 'ttTt.hhssssssss',
          'ttTt..hssssssss', 'ttTt..h.sssssss', 'tTtt.....ssssss', 'tTtt.......ssss', 'tTt.........zss', 'tTt.........zss',
          'tTt.....kkkkkzs', '.tt...kkwwwkkkw', '.tt..kkwccccwkw', '.t..kkwcccccckw', '..kkkwccccccccc', '.kkkwcccccccccc',
        ],
      },
      S: {
        w: 17, cy: 8, fade: 3, eye: [2, 8], mouth: 11, blush: [4, 10], tail: [4, 16],
        rows: ['........h', '.....hhhh', '..w.hhHHH', '.wwwhhhhh', 'tthhhhhhh', 'tthhhhhhh', 'tThhhshhs', 'tThhsssss', 'tThssssss', 'tThssssss', 'tT.hsssss', 'tT..sssss', 'tT....sss', 't......zs', 't....kkzs', '...kkwwkw', '.kwcccccc'],
      },
      X: {
        w: 11, cy: 4, fade: 1, eye: [1, 3], mouth: 5, tail: [1, 7],
        rows: ['....hh', 'w.hhhh', 'wwhhhh', 'thhsss', 'thssss', 'thssss', 't..sss', 't...zs', '..kkkw'],
      },
    },
    sarah: {
      L: {
        w: 29, cy: 14, fade: 5, eye: [2, 12], mouth: 18, blush: [6, 16], earring: [9, 15], tail: [11, 27],
        // A side parting on her left: the fringe sweeps across and down over the other side.
        patch: [[7, 16, 'sss'], [8, 9, 'hhhhhh'], [8, 15, 'ssss'], [9, 8, 'hhhhh'], [10, 8, 'hhh'], [26, 14, '4']],
        rows: [
          '..........hhhhh', '........hhHHHHH', '......hhHHHhhhh', '.....hhHhhhhhhh', '....hhhhhhhhhhh', '....hhhhhhhhhhh',
          '...hhhhhhhhhhhh', '...hhhhhhhhhhhh', '...hhhhhhhhhsss', '...hhhhhhhsssss', '...hhhhhsssssss', '..thhhhssssssss',
          '..thhhsssssssss', '..thhhsssssssss', '..thhhsssssssss', '..thhhhssssssss', '..tthhhssssssss', '..tthhhhsssssss',
          '..tthhhh.ssssss', '..tthhhh...ssss', '..tthhhh.....ss', '..tthhhh.....zs', '..tthhhh.....zs', '..tthhhhcccccss',
          '..tthhhcccccccs', '.tthhhccccccccc', '.tthhcccccccccc', 'cthhccccccccccc', 'ccccccccccccccc', 'ccccccccccccccc',
        ],
      },
      S: {
        w: 17, cy: 8, fade: 3, eye: [2, 8], mouth: 11, tail: [7, 16],
        patch: [[5, 5, 'hhhh'], [6, 5, 'hh'], [5, 10, 'ss']],
        rows: ['.....hhhh', '...hhHHHH', '..hhHhhhh', '.hhhhhhhh', '.hhhhhhhh', '.hhhhhhss', '.hhhsssss', 'thhssssss', 'thhssssss', 'thhssssss', 'thhhsssss', 'thhh.ssss', 'thhh...ss', 'thhh...zs', 'thhhcccss', 'thccccccc', 'ccccccccc'],
      },
      X: {
        w: 11, cy: 4, fade: 1, eye: [1, 3], mouth: 5, tail: [3, 8],
        patch: [[2, 4, 'h'], [2, 6, 'ss']],
        rows: ['..hhhh', '.hhhhh', 'hhhhss', 'hhssss', 'hhssss', 'thssss', 'th.sss', 'th..zs', 'tccccs'],
      },
    },
    adrian: {
      L: {
        w: 29, cy: 14, fade: 5, eye: [2, 12], mouth: 19,
        // The quiff, swept up and over to his right; a moustache.
        patch: [[0, 9, 'hhhhhhhh'], [1, 8, 'hhHHH'], [2, 9, 'HH'], [18, 13, 'hhh']],
        rows: [
          '...............', '..........hhhhh', '........hhhHHHH', '.......hhhhhhhh', '......hhhhhhhhh', '......hhhhhhhhh',
          '......hhhhhhhhh', '......hhhhsssss', '......hhsssssss', '......hssssssss', '.....zsssssssss', '....zzsssssssss',
          '....zzsssssssss', '....zzsssssssss', '.....zsssssssss', '......sssssssss', '......hssssssss', '......hhsssssss',
          '......hhhssssss', '.......hhhsssss', '........hhhhhhh', '..........hhhhh', '............zss', '............zss',
          '......CCCCCCcck', '....CCCCCCCCCck', '...CCCCCCCCCCck', '..CCCCCCCCCCCck', '.CCCCCCCCCCCCck', 'CCCCCCCCCCCCCck',
        ],
      },
      S: {
        w: 17, cy: 8, fade: 3, eye: [2, 8], mouth: 11,
        patch: [[0, 5, 'hhhh'], [1, 4, 'hhH'], [10, 7, 'hhh']],
        rows: ['.........', '....hhhHH', '...hhhhhh', '..hhhhhhh', '..hhhhhhh', '..hhsssss', '..hssssss', '.zsssssss', '.zsssssss', '..sssssss', '..hssssss', '..hhsssss', '...hhhhhh', '.....hhhh', '.......zs', '..CCCCcck', 'CCCCCCcck'],
      },
      X: {
        w: 11, cy: 4, fade: 1, eye: [1, 3], mouth: 5,
        patch: [[0, 2, 'hh']],
        rows: ['...hhh', '..hhHH', '.hhhhh', '.hssss', 'zsssss', '.sssss', '.hhsss', '..hhhh', '..CCck'],
      },
    },
    // Rita X: long waves swept over her right shoulder, bright cat-eye glasses, a drop earring on the bare side, a
    // beauty mark, a narrow jaw and fuller lips; a blazer over an open blouse.
    rita: {
      L: {
        w: 29, cy: 14, fade: 5, eye: [2, 12], mouth: 18, blush: [6, 16], tail: [11, 29],
        patch: [[15, 5, 'w'], [16, 5, 'w'], [17, 20, '0']],
        over: [[11, 6, '4444444', true], [10, 5, '4', true], [12, 6, '4', true], [12, 13, '4', true], [12, 14, '4']],
        mouths: {
          closed: ['.1.1.', '00000', '.111.'], talk1: ['.111.', '.000.', '.111.'], talk2: ['.111.', '00000', '01110', '00000', '.111.'],
          shout: ['.111.', '00000', '01110', '01110', '00000'], o: ['.1.', '0.0', '.0.'], frown: ['.111.', '00000', '0...0'],
          grin: ['1.....1', '0000000', '0444440', '.00000.'], flat: ['.111.', '00000'],
        },
        rows: [
          '.............................', '...........hhhhhhh...........', '.........hhhHHHHHhhh.........', '.......hhhHhhhhhhhhhhh.......', '......hhhhhhhhhhhhhhhhhh.....', '.....hhhhhhhhhhhhhhhhhhhh....',
          '.....hhhhhhhhhhhhhhhhhhhhh...', '....hhhhhhhhhhhhhhhhhhhhhh...', '....hhhhhhhhhhhhhhhhhhhhhhh..', '....hhhhhhhhhhhhhhhhhhhhhhh..', '....hhhhssssssssshhhhhhhhhhh.', '....hhhsssssssssssshhhhhhhhht',
          '....hhssssssssssssssssshhhhtt', '....hsssssssssssssssssshhhhtt', '.....sssssssssssssssssshhhhtt', '......ssssssssssssssssshhhTtt', '......ssssssssssssssssshhhTtt', '.......sssssssssssssss.hhTtt.',
          '........sssssssssssss..hhTtt.', '.........sssssssssss..hhhTtt.', '..........sssssssss..hhhhTtt.', '............sssss...hhhhhTtt.', '.............zsz...hhhhhTtt..', '.............zsz..hhhhhTtt...',
          '......CCCCkwzssswkhhhhTtt....', '....CCCCCCkwsssswkhhhTtt.....', '..CCCCCCCCCkwssswkCChTttCC...', '.CCCCCCCCCCkwszswkCCCtttCCCC.', 'CCCCCCCCCCCkwwzwwkCCCCttCCCCC', 'CCCCCCCCCCCCkwwwkCCCCCCCCCCCC',
        ],
      },
      S: {
        w: 17, cy: 8, fade: 3, eye: [2, 8], mouth: 11, blush: [4, 10], tail: [7, 16],
        over: [[7, 4, '4444', true], [7, 8, '4'], [6, 3, '4', true], [8, 4, '4', true]],
        rows: ['.................', '......hhhhh......', '....hhhHHHhhh....', '...hhhhhhhhhhh...', '...hhhhhhhhhhhh..', '..hhhhhhhhhhhhhh.', '..hhhssssshhhhhh.', '..hssssssssssshht', '..hssssssssssshtt', '..sssssssssssshtt', '..w.ssssssssshTt.', '....sssssssss.hTt', '.....sssssss.hhTt', '.......zsz..hhTt.', '....CCkwswkhhTt..', '..CCCCCkwkCCTtCC.', 'CCCCCCCkwkCCCtCCC'],
      },
      X: {
        w: 11, cy: 4, fade: 1, eye: [1, 3], mouth: 5, tail: [3, 8],
        over: [[2, 3, '44', true], [2, 5, '4']],
        rows: ['...hhhhh...', '..hhhhhhhh.', '.hhhssshhhh', '.hssssssshT', '.sssssssshT', '..ssssssshT', '...ssssshTt', '....zszhTt.', '..CCkwkCtCC'],
      },
    },
    // Ultren: a chrome war machine, front on. A segmented skull with a crest down the middle, an angry brow
    // over deep sockets with glowing slit eyes, hooks sweeping down from the temples, a long narrow jaw, a cabled neck
    // and heavy armoured shoulders.
    ultren: {
      L: {
        w: 29, cy: 14, fade: 5, eye: [2, 9], mouth: 17,
        mouths: {
          closed: ['00000'], talk1: ['00000', '03330', '.000.'], talk2: ['00000', '03430', '03430', '.000.'],
          shout: ['0000000', '0344430', '0344430', '.00000.'], o: ['.000.', '03330', '.000.'], frown: ['.000.', '0...0'],
          grin: ['0.....0', '.00000.', '..333..'], flat: ['00000'],
        },
        rows: [
          '...........zssS', '.........zsshzS', '........zsshszS', '.......zsshsszS', '.......zshssszS', '.....h.zhsssszS',
          '....zh.zssssszS', '....zh.z00ssszS', '....zh.z00000zS', '....z..z00000zS', '....z..zs0000zs', '....z..zss000zs',
          '....z..zsSsszss', '....z...zhhzsss', '....z....zhzsss', '.....z...zhzsss', '.....z....zzsss', '......z...zssss',
          '.......z...zsss', '........z...zss', '.............zs', '............hsh', '.........CCchsh', '.....kkkCCcchsh',
          '...kccckCCcchsh', '..kcccckCCcchsh', '.kccccckCCccchk', 'kccccckCCcccchk', 'cccccckCCcccchk', 'cccccckCCcccchk',
        ],
      },
      S: {
        w: 17, cy: 8, fade: 3, eye: [2, 5], mouth: 11,
        mouths: { closed: ['000'], talk1: ['000', '030'], talk2: ['000', '343', '000'], shout: ['000', '343', '343', '000'], o: ['0'], frown: ['.0.', '0.0'], grin: ['0.0', '030'], flat: ['000'] },
        rows: ['......zsS', '....zshzS', '...zshszS', '...zhsszS', '.h.zssszS', '.z.z00szS', '.z.z000zs', '.z.zs00zs', '.z.zsszss', '..z.zhzss', '...z.zhss', '.....zsss', '.......zs', '......hsh', '..kkCchsh', 'kcckCCchk', 'kcckCCcck'],
      },
      X: {
        w: 11, cy: 4, fade: 1, eye: [2, 3], mouth: 6,
        mouths: { closed: ['000'], talk1: ['030'], talk2: ['333'], shout: ['333'], o: ['0'], frown: ['0'], grin: ['000'], flat: ['000'] },
        rows: ['...zsS', '.zshzS', '.zsszS', '.z00zS', '.zsszs', '..zsss', '...zss', '....hs', '.kCChs'],
      },
    },
    // GlayOS: her front view, a tall white pill of a head with a dark visor slot and one glowing eye, grey flaps at its
    // sides, hanging from a dark cabled neck. No mouth: the eye does the talking.
    glayos: {
      L: {
        w: 29, cy: 14, fade: 3, eye: [0, 12], mouth: null, oneEye: true,
        patch: [[18, 14, '3']],
        rows: [
          '............hHhHh..h.........', '............hHhHh..h.........', '............hHhHh.h..........', '............hHhHh.h..........', '...........zhhhhhz...........', '..........zsSSS',
          '........zssSSSS', '....zz.zsssssss', '....zz.zsssssss', '....zz.zsssss11', '....z..zssss100', '.......zssss100',
          '.......zssss100', '.......zssss100', '.......zssss100', '.......zssss100', '.......zssss100', '.......zssss100',
          '.......zssss100', '.......zssss100', '.......zssss100', '.......zssss100', '.......zssss100', '.......zssss100',
          '.......zsssss11', '.......zsssssss', '.......zsssssss', '........zssssss', '.........zzssss', '...........zzzz',
        ],
      },
      S: {
        w: 17, cy: 8, fade: 3, eye: [0, 6], mouth: null, oneEye: true,
        rows: ['......hhH', '......hhH', '......zhz', '.....zsSS', '.z.zsssss', 'zz.zsss11', 'z..zsss10', '...zsss10', '...zsss10', '...zsss10', '...zsss10', '...zsss10', '...zsss11', '...zsssss', '....zzsss', '......zzz', '.........'],
      },
      X: {
        w: 11, cy: 4, fade: 1, eye: [0, 4], mouth: null, oneEye: true,
        rows: ['....Hh', '...zzz', '..zsSS', '..zs11', '..zs10', '..zs10', '..zs11', '..zsss', '...zzz'],
      },
    },
    // Ken Kai, who made Roamies (shown on the About page, not a look): a textured dark fringe over faded sides,
    // and a hoodie with its drawstrings.
    ken: {
      L: {
        w: 29, cy: 14, fade: 5, eye: [2, 12], mouth: 18,
        patch: [[0, 10, 'hh.h'], [0, 16, 'h.hh'], [1, 9, 'hhhHhhh'], [7, 15, 'shh'], [8, 16, 'h']],
        rows: [
          '...............', '.........hhhhhh', '.......hhhhhhhh', '......hhhhHHhhh', '.....hhhhhhhhhh', '.....Hhhhhhhhhh',
          '.....HHhhhhhhhh', '.....HHhshhshhh', '.....HHssshssss', '.....Hsssssssss', '.....zsssssssss', '....zzsssssssss',
          '....zzsssssssss', '....zzsssssssss', '.....zsssssssss', '......sssssssss', '......sssssssss', '.......ssssssss',
          '.......ssssssss', '........sssssss', '..........sssss', '............sss', '............zss', '............zss',
          '........cccccCz', '.....CCCCCcccCc', '...CCCCCCCCCwCC', '..CCCCCCCCCCwCC', '.CCCCCCCCCCCwCC', 'CCCCCCCCCCCCkCC',
        ],
      },
      S: {
        w: 17, cy: 8, fade: 3, eye: [2, 8], mouth: 11,
        patch: [[0, 5, 'h.h'], [0, 10, 'h'], [4, 9, 'sh']],
        rows: ['.........', '....hhhhh', '...hhhHhh', '..Hhhhhhh', '..Hhhshhs', '..Hssssss', '..sssssss', '.zsssssss', '.zsssssss', '..sssssss', '..sssssss', '...ssssss', '....sssss', '......sss', '.......zs', '...CCcccz', 'CCCCCCCwC'],
      },
      X: {
        w: 11, cy: 4, fade: 1, eye: [1, 3], mouth: 5,
        patch: [[0, 3, 'h.hh']],
        rows: ['......', '.hhhhh', '.Hhshh', '.sssss', 'zsssss', '.sssss', '..ssss', '...zss', '..CCwC'],
      },
    },
  };
  // Mirror the half rows once. w is the whole width (odd, so there's a centre column).
  for (const who in ART) for (const sz in ART[who]) {
    const a = ART[who][sz], half = (a.w + 1) / 2;
    a.rows = a.rows.map((r) => (r.length === a.w ? r : r.length === half ? r + [...r.slice(0, -1)].reverse().join('') : (console.warn(`people.js: ${who} ${sz} row "${r}" is ${r.length} wide, not ${half} or ${a.w}`), r)));
    a.cx = half - 1;
    for (const [j, i, str] of a.patch ?? []) a.rows[j] = a.rows[j].slice(0, i) + str + a.rows[j].slice(i + str.length);
  }

  // Eyes, drawn for the viewer's-right eye and mirrored for the left. Each: open, wide, shut, happy, dizzy, sleepy.
  const EYES = {
    anime: {
      L: { open: ['00000.', '044100', '01110.', '01220.', '.222..'], wide: ['00000.', '044100', '01110.', '01110.', '01220.', '.222..'], shut: ['......', '......', '000000', '.0....'], happy: ['......', '.000..', '0...0.'], dizzy: ['0...0', '.0.0.', '..0..', '.0.0.', '0...0'], sleepy: ['......', '......', '00000.'] },
      S: { open: ['00', '40'], wide: ['00', '40', '00'], shut: ['..', '00'], happy: ['.0.', '0.0'], dizzy: ['0.0', '.0.', '0.0'], sleepy: ['..', '00'] },
      X: { open: ['0', '0'], wide: ['0', '0'], shut: ['.', '0'], happy: ['0'], dizzy: ['0'], sleepy: ['.', '0'] },
    },
    sarah: {
      L: { open: ['.000.', '04100', '.111.'], wide: ['.000.', '04100', '01100', '.000.'], shut: ['.....', '.....', '0000.'], happy: ['.....', '.000.', '0...0'], dizzy: ['0.0', '.0.', '0.0'], sleepy: ['.....', '.....', '.000.'] },
      S: { open: ['00', '40'], wide: ['00', '40', '00'], shut: ['..', '00'], happy: ['.0.', '0.0'], dizzy: ['0.0', '.0.'], sleepy: ['..', '00'] },
      X: { open: ['0', '0'], wide: ['0', '0'], shut: ['.', '0'], happy: ['0'], dizzy: ['0'], sleepy: ['.', '0'] },
    },
    rita: {
      L: { open: ['.22200', '00000.', '04110.', '01110.', '.222..'], wide: ['.22200', '00000.', '04110.', '01110.', '01110.', '.222..'], shut: ['......', '......', '....00', '00000.', '.0.0..'], happy: ['......', '......', '.000.0', '0...0.'], dizzy: ['0...0', '.0.0.', '..0..', '.0.0.', '0...0'], sleepy: ['......', '......', '......', '00000.', '....00'] },
      S: { open: ['00', '40'], wide: ['00', '40', '00'], shut: ['..', '00'], happy: ['.0.', '0.0'], dizzy: ['0.0', '.0.'], sleepy: ['..', '00'] },
      X: { open: ['0', '0'], wide: ['0', '0'], shut: ['.', '0'], happy: ['0'], dizzy: ['0'], sleepy: ['.', '0'] },
    },
    // Glowing slits in deep sockets, angled down to the middle.
    ultren: {
      L: { open: ['...44', '.4444', '4443.'], wide: ['..344', '44444', '44444', '.443.'], shut: ['...33', '333..'], happy: ['.....', '34444'], dizzy: ['3.3', '.4.', '3.3'], sleepy: ['.....', '33333'] },
      S: { open: ['.4', '44'], wide: ['44', '44'], shut: ['..', '33'], happy: ['..', '44'], dizzy: ['3.', '.3'], sleepy: ['..', '33'] },
      X: { open: ['4'], wide: ['4'], shut: ['3'], happy: ['4'], dizzy: ['4'], sleepy: ['3'] },
    },
    // One round eye, given as its right half from the centre column: a bright core in a glowing ring. It narrows
    // when angry and dims when sad, having no brows.
    glayos: {
      L: { open: ['44', '44', '44'], wide: ['43', '44', '44', '44', '43'], shut: ['..', '..', '33'], happy: ['..', '3.', '.3'], dizzy: ['3.', '.3', '3.'], sleepy: ['..', '..', '22'], angry: ['..', '44', '..'], sad: ['..', '..', '33', '22'] },
      S: { open: ['3', '4', '3'], wide: ['4', '4', '4', '4'], shut: ['.', '3'], happy: ['.', '4'], dizzy: ['3', '4'], sleepy: ['.', '.', '2'], angry: ['.', '4'], sad: ['.', '.', '3'] },
      X: { open: ['4'], wide: ['4'], shut: ['2'], happy: ['4'], dizzy: ['4'], sleepy: ['2'], angry: ['4'], sad: ['2'] },
    },
    ken: {
      L: { open: ['000', '040'], wide: ['000', '040', '000'], shut: ['...', '000'], happy: ['.0.', '0.0'], dizzy: ['0.0', '.0.', '0.0'], sleepy: ['...', '000'] },
      S: { open: ['0', '0'], wide: ['0', '0', '0'], shut: ['.', '0'], happy: ['0'], dizzy: ['0'], sleepy: ['.', '0'] },
      X: { open: ['0', '0'], wide: ['0', '0'], shut: ['.', '0'], happy: ['0'], dizzy: ['0'], sleepy: ['.', '0'] },
    },
    adrian: {
      L: { open: ['000', '040'], wide: ['000', '040', '000'], shut: ['...', '000'], happy: ['.0.', '0.0'], dizzy: ['0.0', '.0.', '0.0'], sleepy: ['...', '000'] },
      S: { open: ['0', '0'], wide: ['0', '0', '0'], shut: ['.', '0'], happy: ['0'], dizzy: ['0'], sleepy: ['.', '0'] },
      X: { open: ['0', '0'], wide: ['0', '0'], shut: ['.', '0'], happy: ['0'], dizzy: ['0'], sleepy: ['.', '0'] },
    },
  };
  // Mouths, centred: closed (a small smile), talk1, talk2 (open wider), shout, o, frown, grin, flat.
  const MOUTHS = {
    L: { closed: ['0..0', '.00.'], talk1: ['.00.', '.00.'], talk2: ['.00.', '0110', '0110', '.00.'], shout: ['.00.', '0110', '0110', '0110', '.00.'], o: ['.0.', '0.0', '.0.'], frown: ['.00.', '0..0'], grin: ['000000', '044440', '.0000.'], flat: ['000'] },
    S: { closed: ['0'], talk1: ['0', '0'], talk2: ['.0.', '000', '.0.'], shout: ['.0.', '000', '000', '.0.'], o: ['0'], frown: ['.0.', '0.0'], grin: ['0.0', '.0.'], flat: ['000'] },
    X: { closed: ['0'], talk1: ['0'], talk2: ['00'], shout: ['00'], o: ['0'], frown: ['0'], grin: ['00'], flat: ['0'] },
  };

  // A grid of levels around the figure. -1 is empty; fig marks the figure itself (outlined).
  const grid = (x0, y0, w, h) => ({ x0, y0, w, h, lv: new Int8Array(w * h).fill(-1), fig: new Uint8Array(w * h) });
  const at = (G, gx, gy) => { const x = gx - G.x0, y = gy - G.y0; return x < 0 || y < 0 || x >= G.w || y >= G.h ? -1 : y * G.w + x; };
  const set = (G, gx, gy, l, fig = 0) => { const i = at(G, gx, gy); if (i >= 0) { G.lv[i] = l; if (fig) G.fig[i] = 1; } };
  const get = (G, gx, gy) => { const i = at(G, gx, gy); return i < 0 ? -1 : G.lv[i]; };
  // Stamps rows of '0'-'4' ('.' leaves the cell) with their top-left at (gx, gy), or mirrored with their top-right there.
  const stamp = (G, rows, gx, gy, mirror = false) => rows.forEach((row, j) => {
    for (let i = 0; i < row.length; i++) if (row[i] !== '.') set(G, mirror ? gx - i : gx + i, gy + j, +row[i]);
  });
  // Dark cells all round the figure: anything empty next to a figure cell (not along the faded bottom).
  function outline(G, ok) {
    const out = [];
    for (let y = 0; y < G.h; y++) for (let x = 0; x < G.w; x++) {
      const i = y * G.w + x;
      if (G.lv[i] >= 0) continue;
      const n = (dx, dy) => { const xx = x + dx, yy = y + dy; return xx >= 0 && yy >= 0 && xx < G.w && yy < G.h && G.fig[yy * G.w + xx]; };
      if ((n(1, 0) || n(-1, 0) || n(0, 1) || n(0, -1)) && ok(G.y0 + y)) out.push(i);
    }
    for (const i of out) G.lv[i] = 0;
  }
  const flush = (k, G) => { for (let y = 0; y < G.h; y++) for (let x = 0; x < G.w; x++) { const l = G.lv[y * G.w + x]; if (l >= 0) k.put(G.x0 + x, G.y0 + y, l); } };
  const spring = (st, want, k, c) => {
    const s = (st.swing ??= { x: 0, v: 0 }), dt = Math.min(0.05, st.dt ?? 0.016);
    s.v += ((want - s.x) * k - s.v * c) * dt; s.x += s.v * dt;
    return s.x;
  };

  // Canvas portraits use a 200-unit square. Only fixed geometry belongs in the path cache.
  const mint = '#78ffe2', teal = '#28c4b8', ice = '#e6fffa', dark = '#061618', deep = '#0e5c60';
  const ink = '#020b12', wave = '#103d40', strand = '#217477', skin = '#b4f9e3', shade = '#63cabb';
  const pearl = '#f6fffc', steel = '#408b91', slate = '#153741', ocean = '#0a2231', glass = '#97e9df';
  const paths = new Map(), tau = Math.PI * 2;
  function shape(d) {
    if (!paths.has(d)) paths.set(d, new Path2D(d));
    return paths.get(d);
  }
  function paint(c) {
    const stops = (g, colors) => {
      colors.forEach((col, i) => g.addColorStop(i / (colors.length - 1), col));
      return g;
    };
    const linear = (x, y, u, v, ...colors) => stops(c.createLinearGradient(x, y, u, v), colors);
    const radial = (x, y, r, ...colors) => stops(c.createRadialGradient(x, y, 0, x, y, r), colors);
    const draw = (d, fill, edge, width = 1.6) => {
      const p = shape(d);
      if (fill) { c.fillStyle = fill; c.fill(p); }
      if (edge) { c.strokeStyle = edge; c.lineWidth = width; c.stroke(p); }
    };
    const line = (d, col, w) => draw(d, null, col, w);
    const oval = (x, y, w, h, col, rot = 0) => {
      c.beginPath(); c.ellipse(x, y, w, h, rot, 0, tau); c.fillStyle = col; c.fill();
    };
    const dot = (x, y, r, col) => oval(x, y, r, r, col);
    const glow = (x, y, r, col, strength = 1) => {
      c.save(); c.globalCompositeOperation = 'lighter'; c.globalAlpha *= strength;
      dot(x, y, r, radial(x, y, r, col, col + '55', col + '00')); c.restore();
    };
    const star = (x, y, r) => {
      c.save(); c.translate(x, y); c.scale(r, r);
      draw('M0 -1 Q.08 -.08 .78 0 Q.08 .06 0 1 Q-.1 .06 -.78 0 Q-.1 -.08 0 -1Z', pearl); c.restore();
    };
    return { c, draw, line, dot, oval, glow, star, linear, radial };
  }

  function jelly(p, a) {
    const { c, draw, line, oval, dot, glow, star, radial, linear } = p;
    const { t, lx, ly, open, talk, smile, concern, wink, listen, think, pen, fine, edge, dizzy } = a;
    const skinPath = 'M-93 17C-87 -45 -57 -88 0 -88C57 -88 87 -45 93 17C101 75 61 85 0 85C-61 85 -101 75 -93 17Z';
    c.scale(1 - .018 * a.sway, 1 + .024 * a.sway);
    draw(skinPath, radial(-23, -30, 118, mint, teal, deep, ocean), ink, edge + 3);
    c.save(); c.clip(shape(skinPath));
    oval(0, 46, 97, 54, radial(0, 66, 85, ice, mint, teal + '00'));
    oval(-11, -20, 87, 93, radial(-21, -30, 92, ice + 'ca', mint + '61', mint + '00'));
    draw('M-92 9Q-85 -78 -13 -87Q-73 -59 -83 19Q-91 59 -54 74Q-103 62 -92 9', glass + '96');
    draw('M-68 68C-32 80 79 81 89 17Q85 70 51 74Q-21 93 -68 68', mint);
    glow(0, 52, 43 + 10 * talk, mint, .4 + talk * .5);
    if (!pen) {
      const n = fine ? 21 : 8;
      for (let i = 0; i < n; i++) {
        const phase = t * (think ? 1.8 : .65) + i * 2.4, side = i % 2 ? -1 : 1;
        const x = side * (56 + i % 6 * 5 + 5 * Math.sin(phase)), y = 70 - ((i * 79 + t * (7 + i % 5)) % 128);
        dot(x, y, 1 + i % 3, ice + 'a0');
      }
      line('M-76 44Q-59 82 37 72M84 -3Q92 33 69 54', ice + 'ac', 1.9);
    }
    c.restore();
    line(skinPath, linear(0, -87, 0, 86, ice, teal, mint), edge);
    draw('M-76 -25Q-57 -82 -6 -79C7 -78 2 -68 -15 -66Q-52 -59 -64 -31Q-72 -16 -76 -25', pearl + 'd0');
    oval(56, -55, 5, 13, ice + 'bc', -.7); dot(-78, -10, 4, ice);
    if (fine) star(-46, -63, 9 + 4 * Math.sin(t * 2));
    c.translate(lx * 11, ly * 9);
    for (const side of [-1, 1]) {
      c.save(); c.translate(32 * side, 0);
      if (!pen) { oval(side * 11, 21, 15, 6, mint + 'a0'); glow(side * 12, 20, 18, mint, .3); }
      const lid = open * (side === 1 ? 1 - wink : 1);
      if (dizzy) line('M-9 -10L9 10M-9 10L9 -10', dark, 6);
      else if (lid < .2 || (smile > .8 && !talk)) line('M-10 2Q0 -10 10 2', dark, 6);
      else {
        c.scale(1, lid * (listen ? 1.16 : 1));
        oval(0, 0, 13, 18, ink); oval(1, 9, 9, 6, deep); oval(-4, -6, 4.8, 6, pearl); dot(5, 7, 2.5, mint);
      }
      c.restore();
    }
    c.translate(0, 29);
    if (talk > .08) { oval(0, 0, 13, 5 + 12 * talk, dark); oval(0, 2 + 7 * talk, 8, 3 + talk, teal); }
    else line(concern ? 'M-11 4Q0 -8 11 4' : smile > .3 ? 'M-15 -4Q0 13 15 -4' : 'M-10 0Q0 8 10 0', dark, 5.5);
  }

  // The fixed rail, pivot and camera turn about different centres.
  function surveyor(p, a) {
    const { c, draw, line, dot, oval, glow, linear, radial } = p;
    const { t, lx, ly, talk, listen, think, fine, pen, edge, tilt, sway, open } = a;
    const enamel = linear(-35, -47, 23, 63, pearl, ice, glass, steel, slate);
    const metal = linear(-35, -55, 39, 21, slate, steel, ocean, steel, ink);
    if (!pen) {
      line('M-67 16C-102 -18 -85 -67 -45 -73Q-22 -76 -19 -85M36 -78C89 -77 65 -44 84 -12', ink, 12);
      line('M-67 16C-102 -18 -85 -67 -45 -73Q-22 -76 -19 -85M36 -78C89 -77 65 -44 84 -12', steel, 4);
      line('M-75 -2Q-89 -66 -29 -69M-72 -10Q-81 -56 -32 -64', mint, 1.7);
      draw('M-38 -89L-22 -99H27L41 -84L32 -68L-25 -69Z', metal, dark, 4);
      draw('M-54 -81L-37 -93L21 -94L43 -83L23 -72L-38 -72Z', enamel, ice, 2);
      draw('M-25 -73L23 -76L37 -52L7 -23L-32 -45Z', ink, steel, 3);
      for (let i = 0; i < 4; i++) { c.save(); c.translate(0, i * 6); line('M-15 -69L23 -72', i === 1 ? mint : steel, 3); c.restore(); }
    }
    c.translate(pen ? 0 : lx * 8, pen ? -10 : 10 + ly * 5 + sway * 3);
    c.rotate(pen ? -.18 : -.21 + .12 * lx + tilt + (think ? -.15 : 0));
    if (pen) c.scale(1.1, 1.1);
    draw('M-85 -2Q-83 -38 -57 -51L25 -58L73 -33L83 8L54 41L8 56L-67 35Z', metal, ink, edge + 4);
    for (const s of [-1, 1]) {
      c.save(); c.scale(s, 1);
      c.translate((listen ? 5 : 0) + talk * 4, s * 3);
      draw('M52 -31L72 -27L81 -15V22L61 40L48 15Z', ink, steel, edge);
      draw('M69 -27L81 -19L88 7L72 31L62 33L75 4Z', enamel, mint, 2);
      if (fine) for (let i = 0; i < 5; i++) { c.save(); c.translate(0, i * 6); line('M59 -14H68', i < 1 + 4 * talk ? mint : steel, 2.6); c.restore(); }
      c.restore();
    }
    draw('M-68 -10Q-75 -41 -37 -56Q11 -72 49 -45L67 -21L56 -3Q36 -38 3 -31L-39 -17Z', enamel, ice, edge);
    draw('M-68 -10Q-34 -25 0 -32Q37 -43 56 -3L47 9L-57 19Z', slate);
    draw('M-65 5Q-37 23 12 20L62 4Q65 46 25 70L-1 78L-38 61Z', linear(-27, 23, 21, 72, ice, glass, steel), mint, edge);
    draw('M-34 42Q-2 56 47 33L23 56L4 65L-18 55Z', metal, ink, 2);
    line('M-14 54L4 61L22 54', mint, 3 + talk * 4);
    if (fine) {
      line('M-48 -39Q-24 -56 19 -51M30 -51L44 -32M-44 -48L-37 -26M-44 44L-37 32M43 47L53 28', steel, 1.8);
      line('M-33 -50Q-12 -59 13 -54M-59 20Q-52 39 -35 48', pearl, 3);
      dot(-51, -30, 3.5, ocean); dot(49, -21, 3.4, ocean);
    }
    c.translate(-9 + lx * 8, 4 + ly * 6);
    dot(0, 0, 48, ink); dot(0, 0, 45, linear(0, -44, 6, 42, ice, slate, ink, glass)); dot(0, 0, 40, ink);
    if (!pen) {
      c.save(); c.rotate(t * (think ? 1.8 : .32));
      const n = fine ? 36 : 16;
      for (let i = 0; i < n; i++) {
        c.rotate(tau / n); line('M0 -34V-38', i % 4 ? steel : mint, fine ? 2.6 : 4);
      }
      c.restore();
    }
    const r = (pen ? 32 : 24) + 4 * talk + (listen ? 4 : 0);
    c.scale(1, Math.max(.1, open));
    glow(0, 0, 57, teal, .35 + talk * .3);
    dot(0, 0, r, radial(-3, -4, r + 2, pearl, mint, teal, deep, mint));
    dot(0, 0, r * .62, ink); dot(lx * 4, ly * 4, r * .44, mint); dot(lx * 4, ly * 4, r * .28, pearl);
    glow(0, 0, r * 1.5, mint, .64); oval(-10, -15, 8, 3.5, pearl, -.4);
    c.save(); c.globalCompositeOperation = 'lighter'; oval(0, 0, 56, 1.2, mint + '75'); c.restore();
  }

  function sentinel(p, a) {
    const { c, draw, line, glow, dot, linear } = p;
    const { t, talk, lx, ly, tilt, edge, pen, fine, listen, think, open } = a;
    const alloy = linear(-58, -21, 52, 31, ice, steel, ocean, glass, slate, ink);
    const crown = linear(12, -92, -9, 6, steel, ice, steel, slate, glass);
    const facet = linear(19, -41, 58, 48, pearl, steel, slate, ink, steel);
    c.rotate(tilt * .7);
    if (!pen) {
      draw('M-73 65L-49 48L49 48L73 65L43 84L0 98L-43 84Z', alloy, ink, 4);
      draw('M-51 52L0 80L51 52L37 80L0 92L-37 80Z', ink, steel, 2);
      line('M-39 72L0 88L39 72', teal, 3);
    }
    c.translate(lx * 5, ly * 4 + (pen ? 6 : -6));
    draw('M0 -87L44 -73L69 -43L64 21L37 60L17 78H-17L-37 60L-64 21L-69 -43L-44 -73Z', alloy, dark, edge + 5);
    draw('M0 -45L62 -39L48 33L15 69H-15L-48 33L-62 -39Z', ink);
    for (const s of [-1, 1]) {
      c.save(); c.scale(s, 1);
      c.save(); c.rotate((listen ? .08 : 0) + .018 * a.sway);
      draw('M49 -39L82 -76L77 -6L66 26L55 34Z', facet, glass, edge);
      draw('M61 -29L79 -60L69 -17L61 -3Z', ink);
      line('M67 -26L75 -48', mint, 3); c.restore();
      draw('M4 -15L11 -69L31 -85L57 -63L62 -37L37 -28Z', facet, dark, 2.6);
      draw('M15 -37L31 -80L47 -65L28 -62Z', crown);
      draw('M5 -10L22 -37L57 -52L48 -33L17 -12Z', alloy, ice, 1.8);
      draw('M60 -21L54 3L32 20L21 47L33 54L56 29L65 -5Z', facet, glass, 2.6);
      draw('M28 38L39 17L56 7L49 21Z', ink);
      line('M37 29L49 15', teal, 2.7);
      if (fine) {
        line('M53 -56L36 -48L29 -40M60 -10L55 9M57 25L43 41M68 -7L72 -19', ice, 1.5);
        dot(54, 14, 2.2, ice); dot(64, -33, 2.5, deep);
        for (let i = 0; i < 5; i++) { c.save(); c.translate(35 - 3 * i, 44 + 5 * i); line('M0 0L8 -6', steel, 2.3); c.restore(); }
      }
      c.save(); c.translate(0, -9); c.scale(1, Math.max(.23, open) * (pen ? 1.5 : 1));
      glow(30, -1, 30, mint, .38 + talk * .38);
      draw('M10 3L50 -12L42 1L23 7Z', pearl, mint, 3.4);
      line('M13 3L58 -14', mint, 1.6); glow(28 + lx * s * 9, 1, 15, ice, .7); c.restore();
      c.restore();
    }
    draw('M0 -91L26 -80L13 -38L0 -14L-13 -38L-26 -80Z', crown, dark, 2.5);
    draw('M0 -87L18 -76L5 -57L0 -24L-4 -55Z', alloy);
    draw('M0 -68L6 -57L0 -38L-6 -57Z', ink); glow(0, -54, 14, teal, .5);
    dot(0, -54, 3 + (think ? 1.5 * Math.sin(t * 6) : 0), mint);
    draw('M0 -19L17 12L23 36L0 23L-23 36L-17 12Z', alloy, ink, 2);
    draw('M0 -14L8 14L0 20Z', glass);
    c.translate(0, talk * 6);
    draw('M-25 32L0 25L25 32L19 66L0 81L-19 66Z', facet, steel, edge);
    draw('M-22 35L0 28L22 35L14 54L0 64L-14 54Z', ink);
    for (let i = -2; i <= 2; i++) {
      const h = 15 - 3 * Math.abs(i) + talk * (4 + 5 * Math.cos(12 * t + i));
      c.fillStyle = talk || !i ? mint : steel; c.fillRect(i * 6 - 1.7, 39 - talk * 3, 3.4, h);
    }
    line('M-14 61L0 72L14 61', ice, 2);
  }

  function eyes(p, a, who) {
    const { c, draw, line, dot, oval, star, linear } = p;
    const { lx, ly, open, wink, listen, think, concern, fine, pen, smile, dizzy } = a;
    const anime = who === 'anime', beard = who === 'adrian', rita = who === 'rita';
    const soft = who === 'sarah';
    const eye = anime ? 'M-15 0Q-13 -17 1 -17Q18 -18 17 -3Q16 16 1 16Q-13 16 -15 0Z'
      : soft ? 'M-14 2Q-6 -13 8 -7Q15 -4 15 0Q9 10 -4 7Z'
      : beard ? 'M-14 2Q-3 -10 15 -3Q6 8 -14 2Z' : 'M-14 3Q-6 -11 14 -4Q9 8 -5 6Z';
    for (const side of [-1, 1]) {
      c.save(); c.translate(side * (anime ? 27 : 23), 0); c.scale(side, 1);
      const lid = open * (side === 1 ? 1 - wink : 1);
      const lift = (think && side > 0 ? 7 : listen || a.raised ? 4 : 0) + (anime ? 8 : soft ? 3 : 0);
      if (!pen) {
        c.save(); c.translate(0, -lift); c.rotate(concern || a.stern ? -.22 : rita ? -.07 : 0);
        draw(beard ? 'M-15 -10L-14 -17L5 -19L19 -13L5 -14Z' : 'M-14 -12Q5 -27 19 -13Q6 -20 -12 -10Z', ink); c.restore();
      }
      if (dizzy) line('M-8 -7L8 7M-8 7L8 -7', dark, 4);
      else if (lid < .25 || smile > .88 && !a.talk) line('M-13 2Q0 -10 14 0', ink, 4.4);
      else if (pen) { oval(lx * side * 4, 0, 9, (anime ? 15 : 10) * lid, ink); dot(-2, -3, 3, ice); }
      else {
        c.save(); c.scale(1, lid * (listen ? 1.15 : 1) * (a.small && !anime ? 1.26 : 1));
        draw(eye, pearl, deep, 1.6);
        c.save(); c.clip(shape(eye));
        const x = lx * side * (anime ? 4.5 : 3), y = ly * 2 - (anime ? 0 : .5), r = anime ? 13 : soft ? 8.4 : 7.3;
        dot(x, y, r, linear(0, -r, 0, r, ink, deep, mint));
        dot(x, y - 1, r * .72, ink);
        if (anime) { oval(x, y + 8, 6, 3, mint); star(x + side * 4, y + 6, 4); }
        c.restore();
        if (anime) draw('M-16 1Q-13 -22 10 -18L21 -22L17 -16L23 -17L17 -8L15 1Q13 -24 -10 -10Z', ink);
        else if (soft) draw('M-15 4Q-7 -14 9 -9L18 -10L15 -6L20 -7L15 0Q2 -14 -15 4Z', ink);
        else draw(beard ? 'M-15 3Q-2 -10 17 -4L14 -1Q0 -5 -15 3Z' : 'M-15 4Q-11 -10 12 -7L20 -11L16 -5L20 -6L11 0Q-1 -8 -15 4Z', ink);
        dot(x - side * r * .36, y - r * .26, r * .27, pearl);
        if (fine) line(anime ? 'M-9 14Q-2 19 8 15' : 'M-8 9Q2 12 11 6', strand, 1.3);
        c.restore();
      }
      if (rita) {
        // Frames are relative to the bridge, independent of eye position and blinking.
        c.translate(-23, 0);
        const frame = 'M3 -6Q13 -15 28 -15L52 -20L46 -6Q40 16 21 16Q6 16 3 -6Z';
        draw(frame, teal + '18', mint, pen ? 12 : 6.8); line(frame, ink, pen ? 8 : 4.6);
        draw('M4 -7Q14 -18 46 -18L39 -13Q17 -12 4 -4Z', ink);
        if (fine) {
          c.save(); c.clip(shape(frame)); c.translate(-48 + 130 * ((a.t % 5.6) / 5.6), 0);
          draw('M-5 -24L-18 17H-9L4 -24ZM8 -24L-3 16H0L11 -24Z', ice + '84'); c.restore();
          star(43, -15, 4 + 2 * a.sway);
        }
      }
      c.restore();
    }
    if (rita) line('M-5 -5Q0 -9 5 -5', ink, pen ? 7 : 4);
  }

  function expression(p, a, who) {
    const { c, draw, line, dot, oval, radial, linear } = p;
    const { lx, ly, smile, talk, concern, fine, pen } = a;
    const anime = who === 'anime', beard = who === 'adrian', rita = who === 'rita';
    c.save(); c.translate(lx * 5 + (rita ? -3 : beard ? 2 : 0), ly * 3 + (anime ? 2 : -5));
    if (!pen) {
      for (const side of [-1, 1]) {
        const x = side * 33, y = anime ? 21 : 13;
        oval(x, y, 18, 10, radial(x, y, 17, teal + '95', teal + '00'));
        if (fine && anime) for (let i = 0; i < 3; i++) { c.save(); c.translate(x - 6 + i * 5, y); line('M0 2L3 -2', strand, 1.5); c.restore(); }
      }
      if (!anime) {
        draw(beard ? 'M-4 -4L-9 17L0 21L9 16L2 14Z' : 'M0 -1L-5 15L0 18L6 14L0 13Z', linear(-8, 12, 5, 17, strand, shade, skin));
        line(beard ? 'M-8 17L0 21L7 18' : 'M-4 16L0 18L4 16', deep, 1.7);
        line('M-3 13L0 12', pearl, 2.2);
      } else dot(0, 17, 1.7, deep);
    }
    eyes(p, a, who);
    if (rita && fine) dot(28, 20, 1.9, dark);
    c.translate(lx * 1.5, anime ? 30 : beard ? 33 : 29);
    c.rotate(rita ? -.09 : beard ? .045 : 0);
    const lift = concern ? -6 : smile * 5 + (who === 'sarah' ? 2 : 0);
    if (pen) {
      if (talk > .1) oval(0, 0, 13, 6 + talk * 8, beard ? ice : ink);
      else line(concern ? 'M-10 5Q0 -7 10 5' : 'M-12 0Q0 9 12 0', beard ? ice : ink, 6);
    } else {
      c.scale((anime ? .73 : rita ? .88 : 1) * (a.round ? .6 : 1), 1);
      if (rita || who === 'sarah') draw('M-15 -1Q-6 -6 0 -3Q7 -6 15 -2Q2 13 -15 -1', strand);
      c.beginPath(); c.moveTo(-14, -1 - lift); c.quadraticCurveTo(0, lift + 1, 14, -1 - lift);
      c.quadraticCurveTo(0, lift + 6 + talk * 19, -14, -1 - lift); c.fillStyle = ink; c.fill();
      if (talk > .28 || smile > .3 || who === 'sarah' && !concern) {
        c.beginPath(); c.moveTo(-11, -lift * .5); c.quadraticCurveTo(0, 1, 11, -lift * .5);
        c.quadraticCurveTo(0, lift + 5, -11, -lift * .5); c.fillStyle = pearl; c.fill();
      }
      if (talk > .6) oval(0, 8, 5, 2, teal);
      if (fine && !anime && !beard) line('M-4 6L1 6', mint, 1.6);
      if (fine && beard) line('M-6 5Q2 7 7 4', skin, 1.6);
    }
    c.restore();
  }

  function portraiture(p, a, who) {
    const { c, draw, line, dot, oval, glow, star, linear, radial } = p;
    const { fine, small, pen, tilt, lx, ly, sway, t } = a;
    const anime = who === 'anime', rita = who === 'rita', beard = who === 'adrian';
    const hair = linear(-52, -65, 50, 31, deep, ocean, ink, wave, ink);
    const sheen = linear(-63, -69, 61, -28, mint, strand, slate, teal, wave);
    const fabric = linear(-82, 61, 78, 92, strand, ink, slate, ink, deep);
    const face = radial(-12, -3, 72, pearl, skin, shade, strand);
    const rim = pen ? 6 : small ? 3.9 : 2.2;
    if (pen) { c.scale(anime ? 1 : 1.12, 1.12); c.translate(0, 12); }
    if (!anime && !beard) {
      c.save(); c.transform(1, 0, .045 * sway + .09 * tilt, 1, 0, 0);
      if (rita) {
        draw('M-66 -17Q-72 -89 14 -90C85 -83 65 -33 80 13Q96 49 75 58Q64 76 90 80Q64 95 47 63L35 82L-49 58Z', hair, mint, rim);
        draw('M54 -31Q84 17 75 34Q54 54 71 74Q40 65 54 37Q68 13 54 -31', sheen);
        line('M71 -4Q92 23 70 50Q60 64 76 74', teal, 2);
      } else {
        draw('M-69 -26C-79 -94 44 -112 64 -53C78 -23 64 18 87 35Q100 49 78 61Q96 78 63 80L16 62L-69 78Q-100 68 -83 53Q-99 36 -79 20Q-69 10 -69 -26Z', hair, mint, rim);
        draw('M-65 -7Q-66 22 -81 34Q-91 46 -71 54Q-87 45 -74 36Q-59 25 -65 -7M47 50Q84 57 68 79Q82 72 77 62Q72 47 47 50', sheen);
      }
      c.restore();
    }
    if (!pen) {
      draw('M-89 92Q-86 71 -57 65L-24 52H24L58 65Q85 71 89 92Q0 103 -89 92Z', fabric, mint, rim);
      draw('M-20 34L-24 59L0 86L25 59L20 34Z', linear(0, 44, 0, 81, deep, shade, skin), dark, 1.8);
      if (anime) {
        draw('M-28 52L0 74L27 52L52 62L17 96H-18L-53 62Z', ice, deep);
        draw('M-31 65L0 76L32 65L21 91L0 82L-23 91Z', sheen, mint, 2.6);
        draw('M0 67L10 79L0 93L-10 79Z', dark, mint, 2); star(0, 79, 7); glow(0, 79, 14, mint, .42);
      } else if (rita) {
        draw('M-25 47L0 80L24 47L42 64L13 96H-13L-42 64Z', ice, deep);
        draw('M-34 49L-6 96H-38L-57 80L-47 74L-58 69ZM35 49L7 96H36L56 80L46 74L57 69Z', ocean, teal, 2);
        line('M-34 51L-8 96M35 51L9 96M-39 77L-31 85M-39 85L-31 77', mint, 2.6);
      } else if (beard) {
        draw('M-70 78L-55 43L-30 36L-6 93L-41 83L-62 93ZM70 78L55 43L30 36L6 93L41 83L62 93Z', fabric, teal, rim);
        line('M-51 55L-20 90M51 55L20 90', steel, 3);
        line('M-80 83L-65 80M80 83L65 80', mint, 3);
      } else {
        draw('M-47 60Q-4 87 46 60L32 83L3 94L-43 82Z', linear(0, 60, 0, 92, teal, slate), glass, 2);
        line('M-41 67Q-3 89 40 67M-40 74Q-12 90 26 83', deep, 3);
      }
    }
    c.translate(lx * 2, ly * 2 + (pen ? 0 : -6)); c.rotate(tilt + (rita ? -.055 : beard ? .035 : 0));
    if (anime) {
      for (const side of [-1, 1]) {
        c.save(); c.scale(side, 1); c.translate(60, -44); c.rotate(.085 * Math.sin(t * 2.4 + side) + .06 * side * lx);
        draw('M-9 -4C23 -50 43 -16 35 16C28 54 18 75 39 98Q1 94 7 46Q-6 77 18 105Q-23 83 -9 -4Z', hair, mint, rim);
        draw('M1 1Q28 -37 29 -2Q18 -16 1 1M29 6Q8 68 26 87Q-1 69 17 14Z', sheen);
        line('M23 -1Q16 27 12 48', teal, 2.8);
        c.rotate(.23); draw('M-16 -16L7 -22L18 -5L7 15L-13 17Z', ink, glass, 2.8); star(3, -5, 12); glow(4, -6, 15, teal, .58); c.restore();
      }
    }
    for (const s of [-1, 1]) {
      c.save(); c.scale(s, 1); oval(53, 5, 10, 17, shade, .29); line('M53 11Q64 -7 54 -4', deep, 2); c.restore();
    }
    const jaw = beard ? 'M-53 -40Q0 -88 53 -40L51 15L41 46L13 65H-13L-41 46L-51 15Z'
      : anime ? 'M-57 -23Q-56 -79 5 -76Q59 -67 57 -23L52 18Q46 40 0 60Q-47 42 -52 18Z'
      : rita ? 'M-49 -39Q-28 -75 48 -42L46 17Q44 34 5 55Q0 57 -6 54Q-43 31 -46 14Z'
      : 'M-53 -37Q-35 -80 31 -62Q62 -47 49 17Q46 39 8 56Q-6 62 -30 44Q-53 31 -53 3Z';
    draw(jaw, face, ink, 3);
    c.save(); c.clip(shape(jaw));
    draw('M-56 -10Q-34 -60 3 -57Q40 -62 60 -7L66 -61L-49 -69Z', deep + 'a0');
    draw('M34 -52C41 -12 52 18 28 40L3 57L61 39L57 -42Z', deep + '7c');
    line('M-46 -11Q-54 23 -22 43', ice + 'b0', 3); c.restore();
    if (beard) {
      draw('M-52 -9Q-36 31 -18 20Q-4 14 21 20Q42 24 52 -10L49 34Q42 61 16 68H-12Q-51 56 -51 28Z', linear(-41, 18, 36, 53, strand, ocean, ink, wave), dark, 2.4);
      draw('M-20 27Q-12 21 0 25Q9 22 21 26L14 35Q0 41 -13 35Z', shade);
      draw('M-20 30Q-11 18 0 22Q14 18 22 30L9 26L0 27L-10 26Z', ocean);
      line('M-10 42L-5 49M-1 42L1 50M6 41L7 45', strand, 1.8);
      if (fine) {
        line('M-43 24L-36 37M-36 26L-31 35M-31 41L-20 52M-38 43L-22 58M-15 50L-8 58M41 29L34 42M33 35L27 41M27 46L15 56', strand, 2.2);
        line('M-45 26L-38 43L-26 52M33 47L24 55', teal, 1.5);
      }
    }
    if (anime) {
      draw('M-55 33Q-85 -39 -52 -63Q-40 -79 -7 -76L-24 -92Q-2 -94 12 -77C77 -79 77 -1 52 35L44 -23L28 -38L34 -18L7 -47L9 -16L-16 -42L-27 -24L-29 -45Q-47 -29 -55 33Z', hair, mint, rim);
      draw('M-54 -39Q-46 -67 -17 -69L-29 -61Q-1 -76 26 -63L11 -63Q43 -62 55 -34L29 -50L25 -46L4 -56L12 -48L-9 -54L-21 -47L-22 -53Z', sheen);
      line('M-42 -55L-31 -61M-25 -60L-21 -62M21 -59Q42 -51 46 -42', mint, 3);
      line('M-51 -33L-42 -27M-54 -26L-46 -20', ice, 3.3);
      if (fine) line('M-6 -83Q2 -78 5 -67M-38 -43L-24 -51M-11 -46Q-4 -38 3 -29M48 -41Q60 -25 57 5', teal, 1.5);
    } else if (beard) {
      c.save(); c.transform(1, 0, -.025 * sway, 1, 0, 0);
      draw('M-52 1L-60 -36L-68 -59L-52 -55L-55 -78Q-35 -69 -21 -78Q4 -95 38 -87L25 -79L60 -78L51 -66Q68 -52 52 3L42 -36L33 -43Q2 -29 -37 -42L-46 -32Z', hair, mint, rim);
      draw('M-52 -44Q-17 -75 33 -75L20 -66L48 -69Q19 -40 -32 -49L-19 -55Z', sheen);
      draw('M-60 -58L-42 -57L-47 -68L-7 -71L-40 -58L-25 -60L-48 -46Z', steel);
      line('M-31 -48Q-5 -46 22 -60M-30 -64L3 -77M41 -46L51 -37', teal, 2.6);
      if (fine) line('M-25 -53Q0 -53 15 -61M-19 -66Q3 -79 19 -80M36 -62L26 -55M-53 -40L-51 -29M46 -54L55 -46', glass, 1.5);
      c.restore();
    } else if (rita) {
      draw('M-50 8Q-84 -56 -42 -71C-37 -87 -11 -96 25 -86C74 -73 80 -26 57 13C40 41 60 44 45 70Q20 56 36 28Q57 -15 26 -25Q-15 -34 -31 -53Q-49 -43 -50 8Z', hair, mint, rim);
      draw('M-46 -52Q-35 -88 11 -84Q52 -81 61 -42Q31 -78 -1 -62L11 -68Q-21 -63 -46 -52M-29 -51C3 -47 24 -65 48 -23Q38 -38 3 -37Z', sheen);
      draw('M49 -13Q61 -2 46 32Q39 46 46 58Q29 49 46 18Z', strand);
      line('M-33 -63Q-18 -78 9 -78M-24 -47Q-7 -41 11 -43M54 -33Q62 -15 54 -4', mint, 2.7);
      if (fine) line('M-55 -25Q-65 -58 -40 -63M-31 -71Q2 -99 41 -69M15 -58Q36 -56 47 -39M58 7Q42 34 51 45', teal, 1.6);
      c.save(); c.translate(-54, 20); c.rotate(sway * .16); line('M0 0V14', glass, 2.3);
      draw('M0 8L6 17L0 29L-6 17Z', glass, dark, 1.7); star(0, 16, 6); dot(0, 0, 4, pearl); c.restore();
    } else {
      draw('M-57 9Q-73 -40 -52 -66C-37 -88 -9 -93 16 -82Q52 -91 65 -54C81 -12 48 26 78 48Q54 47 48 27C37 1 59 -22 22 -52Q-8 -13 -45 -20L-52 14Z', hair, mint, rim);
      draw('M-57 -12C-69 -57 -30 -91 9 -77Q-13 -74 -33 -53Q-7 -73 17 -69Q-9 -28 -46 -30L-30 -37Q-55 -35 -57 -12M25 -74Q64 -83 63 -31Q54 -59 25 -74', sheen);
      draw('M-63 -21C-33 11 -85 31 -44 59Q-77 62 -75 31Q-48 11 -63 -21Z', hair, teal, 2);
      line('M-56 -38Q-46 -61 -25 -68M-38 -28Q-13 -30 4 -52M32 -69Q52 -58 56 -43', glass, 2.5);
      if (fine) line('M-45 -47Q-20 -72 3 -73M-13 -31Q1 -35 15 -61M47 -64Q76 -40 58 -3Q50 25 72 42M-61 20Q-73 36 -55 51', teal, 1.5);
      dot(-53, 18, 6, strand); dot(-54, 17, 4, ice); glow(-54, 17, 11, mint, .45);
    }
    expression(p, a, who);
    if (fine) {
      const glint = Math.max(0, Math.cos(t * 1.74)) ** 10;
      glow(-34 + 10 * sway, -61, 22, teal, .12 + .35 * glint);
    }
  }

  function portrait(c, who, x, y, radius, st, level, pen = false) {
    const t = st.reduced ? 0 : st.t, small = radius <= 24, [lx, ly] = st.look;
    const listen = st.mode === 'listen', think = st.mode === 'think', sway = Math.sin(t * 1.88);
    const wink = !st.reduced && st.act === 'wave' ? Math.max(0, 1 - Math.abs(st.actA - .4) * 5) : 0;
    const a = {
      t, lx, ly, listen, think, sway, wink, pen, small, fine: !small, edge: pen ? 8 : small ? 4 : 2.4,
      tilt: (listen ? -.09 : think ? .075 : 0) + .046 * lx + .025 * sway - .095 * wink,
      open: st.open * (1 + st.wide * .2) * (1 - .62 * st.sleepy), dizzy: st.dizzy > .4,
      concern: st.mouth === 'frown' || st.brow === 'angry', raised: st.brow === 'raised', stern: st.brow === 'determined',
      smile: st.mouth === 'grin' ? 1 : st.happy, round: st.mouth === 'o',
      talk: Math.max(level, st.mouth === 'talk2' || st.mouth === 'shout' ? .85 : ['o', 'talk1'].includes(st.mouth) ? .45 : 0),
    };
    c.save(); c.translate(x, y); c.scale(radius / 100, radius / 100); c.lineCap = c.lineJoin = 'round';
    const p = paint(c);
    if (who === 'classic') jelly(p, a);
    else if (who === 'glayos') surveyor(p, a);
    else if (who === 'ultren') sentinel(p, a);
    else if (who === 'ken') {
      c.rotate(a.tilt);
      if (!pen) {
        p.draw('M-93 89Q-89 51 -29 48L0 59L29 48Q89 51 93 89Q0 100 -93 89Z', wave, mint, a.edge);
        p.line('M-45 57L-12 91M45 57L12 91M-32 66V82M32 66V82', teal, 5);
      }
      p.draw('M-56 -31C-56 -94 56 -94 56 -31L53 13Q43 46 0 56Q-43 46 -53 13Z', skin, dark, a.edge);
      p.draw('M-58 -3L-68 -37L-56 -64L-66 -73L-31 -77L-17 -92L7 -84L31 -93L38 -80L68 -66L57 -51L63 -17L43 -32L36 -19L17 -40L4 -21L-4 -38L-27 -18L-30 -34Z', wave, mint, a.edge);
      p.line('M-37 -57Q-12 -76 25 -67', strand, 7); expression(p, a, who);
    } else portraiture(p, a, who);
    c.restore();
  }

  const person = (who) => ({
    // Talking: the real voice when it's playing, else a made-up level while it talks.
    level(st) {
      if (st.mode === 'talk' && st.voice != null) return clamp(st.voice * 1.4, 0, 1);
      if (st.mode === 'talk') return clamp(0.5 + 0.5 * Math.sin(st.t * 13) * Math.abs(Math.sin(st.t * 3.1 + 1)), 0, 1);
      return 0;
    },
    // The body: cx, cy (cells) the body point, rad its radius in cells. k: { put, L, th }.
    body(k, cx, cy, rad, st) {
      if (k.ctx) return portrait(k.ctx, who, cx, cy, rad, st, this.level(st));
      flush(k, this.draw(k, Math.round(cx), Math.round(cy), st, rad >= 9 ? 'L' : 'S')); },
    // Pointer form: a pixel arrow tip at the hotspot (hx, hy), the head beside it.
    cursor(k, cx, cy, hx, hy, st) {
      if (k.ctx) return portrait(k.ctx, who, cx + 3, cy + 2, 10, st, this.level(st), true);
      const G = this.draw(k, cx + 2, cy + 2, st, 'X');
      const ARROW = ['4', '44', '444', '4444', '44', '.4'];
      ARROW.forEach((row, j) => { for (let i = 0; i < row.length; i++) if (row[i] !== '.') set(G, hx + i, hy + j, 4, 1); });
      outline(G, () => true);
      flush(k, G);
    },

    draw(k, cx, cy, st, size) {
      const a = ART[who][size], t = st.t, lvl = this.level(st), A = st.act;
      // Body motion: a shake when upset, a droop asleep (the hop on hype is the kit's: by already has it, and a second
      // hop of our own at another rate made it stutter). Talking moves only the mouth, so the head and the speech
      // bubble beside it hold still while it speaks.
      const shake = A === 'upset' && st.actA % 0.9 < 0.32 ? Math.round(Math.sin(t * 48)) : 0;
      const droop = st.sleepy > 0.5 ? 1 : 0;
      const x0 = cx - a.cx + shake, y0 = cy - a.cy + droop;
      const G = grid(x0 - 3, y0 - 4, a.w + 6, a.rows.length + 8);
      // Swinging hair: against the way it moves, a little sway at rest, a toss on hype.
      const swing = spring(st, clamp(-(st.vx ?? 0) / 260, -2.5, 2.5) + Math.sin(t * 1.6) * 0.35 + (A === 'hype' ? Math.sin(st.actA * 6.5) * 1.2 : 0), 30, 6);
      const [tTop, tEnd] = a.tail ?? [0, 1];
      const fadeAt = a.rows.length - a.fade;
      a.rows.forEach((row, j) => {
        for (let i = 0; i < row.length; i++) {
          const ch = row[i];
          if (ch === '.' || ch === ' ') continue;
          // The bottom rows dissolve, more each row, like a projection fading out.
          if (j >= fadeAt && (j - fadeAt + 1) / (a.fade + 1) > (size === 'L' ? k.th(x0 + i, y0 + j) : ((i + j) & 1 ? 0.3 : 0.65))) continue;
          let dx = 0;
          if (SWING.has(ch)) { const u = clamp((j - tTop) / (tEnd - tTop), 0, 1); dx = Math.round(swing * u * u); }
          set(G, x0 + i + dx, y0 + j, LV[ch], 1);
        }
      });
      const c = { G, a, x: x0 + a.cx, y: y0, st, t, size, lvl };
      this.face(c);
      this.extra(c);
      outline(G, (gy) => gy < y0 + fadeAt);
      return G;
    },

    face(c) {
      const { G, a, x, y, st, size, lvl } = c;
      const lx = Math.round(clamp(st.look[0], -1, 1) * (size === 'L' ? 1.2 : 0.6)), ly = Math.round(clamp(st.look[1], -1, 1) * (size === 'L' ? 0.8 : 0.4));
      // With no mouth, the eye talks: it opens wide on the loud parts of the voice.
      const talks = a.mouth == null && st.mode === 'talk' && lvl > 0.45;
      const state = st.dizzy > 0.5 ? 'dizzy' : st.sleepy > 0.5 ? 'sleepy' : st.happy > 0.5 ? 'happy' : st.open < 0.35 && !talks ? 'shut' : st.wide > 0.5 || talks ? 'wide' : 'open';
      // With no brows (the one-eyed head), the eye itself narrows when angry and dims when sad.
      const E = (state === 'open' && a.oneEye && EYES[who][size][st.brow]) || EYES[who][size][state];
      const ex = a.eye[0], ey = y + a.eye[1] + ly - (state === 'wide' ? 1 : 0);
      stamp(G, E, x + ex + lx, ey);
      stamp(G, E, x - ex + lx, ey, true);
      // Brows (where no hair covers them), from the agent's pose or the act.
      const brow = st.brow;
      if (size !== 'X' && !a.oneEye && (brow || who === 'adrian' || who === 'ken')) {
        const by = ey - (size === 'L' ? 2 : 1) - (brow === 'raised' ? 1 : 0), bw = size === 'L' ? 4 : 2;
        for (const s of [1, -1]) for (let i = 0; i < bw; i++) {
          const bx = x + s * (ex + i) + lx;
          const yy = by + ((brow === 'angry' || brow === 'determined') && i === 0 ? 1 : brow === 'sad' && i === bw - 1 ? 1 : 0);
          if (get(G, bx, yy) < 2) continue;
          set(G, bx, yy, who === 'adrian' || who === 'ken' ? 1 : 2 - (brow ? 1 : 0));
        }
      }
      // Blush: always for the anime girl, when happy for Sarah.
      if (a.blush && (who === 'anime' || st.happy > 0.5)) for (const s of [1, -1]) {
        const bx = x + s * a.blush[0] + lx, by = y + a.blush[1] + ly;
        if (size === 'L') { set(G, bx, by, 2); set(G, bx - s, by, 2); } else set(G, bx, by, 2);
      }
      // No mouth (the one-eyed head): nothing more to draw; its eye opens wide on the loud parts instead (see eyeState).
      if (a.mouth == null) return;
      // Mouth: from the voice while it talks, else the pose or act.
      let mouth = st.mouth;
      // Between words, the voice's feeling shows (a frown when it's sad, an o when surprised…).
      if (st.mode === 'talk') mouth = lvl > 0.62 ? 'talk2' : lvl > 0.22 ? 'talk1' : st.rest && MOUTHS[size][st.rest] ? st.rest : 'closed';
      if (!mouth || !MOUTHS[size][mouth]) mouth = st.happy > 0.5 ? 'grin' : 'closed';
      if (st.sleepy > 0.5) mouth = size === 'L' ? 'o' : 'flat';
      const M = a.mouths?.[mouth] ?? MOUTHS[size][mouth];
      stamp(G, M, x + lx - Math.floor((M[0].length - 1) / 2), y + a.mouth + Math.max(0, ly));
    },

    extra(c) {
      const { G, a, x, y, st, t, size } = c;
      for (const [j, i, str, both] of a.over ?? []) for (let n = 0; n < str.length; n++) {
        set(G, x - a.cx + i + n, y + j, +str[n]);
        if (both) set(G, x + a.cx - i - n, y + j, +str[n]);
      }
      // Adrian's beard: a dark band round the jaw under the mouth, drawn after the mouth so the mouth stays clear.
      // Sarah's stud earring, on the side her hair's tucked.
      if (a.earring) { set(G, x + a.earring[0], y + a.earring[1], 4); }
      // The anime girl sparkles when she's thrilled.
      if (who === 'anime' && size !== 'X' && (st.act === 'hype' || st.happy > 0.5)) {
        for (let i = 0; i < 3; i++) {
          if (Math.sin(t * 7 + i * 2) < -0.2) continue;
          const ang = i * 2.1 + t * 1.3, d = size === 'L' ? 15 : 9;
          const sx = Math.round(x + Math.cos(ang) * d), sy = Math.round(y + a.cy - 4 + Math.sin(ang) * d * 0.7);
          if (size === 'L') stamp(G, ['.4.', '444', '.4.'], sx - 1, sy - 1); else set(G, sx, sy, 4);
        }
      }
      // Asleep: a small z rising beside the head.
      if (st.sleepy > 0.5 && size !== 'X') {
        const zx = x + (size === 'L' ? 12 : 7), zy = y + (size === 'L' ? 2 : 0) - (Math.floor(t * 1.5) % 2);
        stamp(G, size === 'L' ? ['444', '..4', '.4.', '4..', '444'] : ['44', '.4', '44'], zx, zy);
      }
    },
  });

  R.classic = person('classic');
  R.people = { anime: person('anime'), sarah: person('sarah'), adrian: person('adrian'), rita: person('rita'), ultren: person('ultren'), glayos: person('glayos'), ken: person('ken') };
})();
