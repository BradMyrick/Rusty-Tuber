"""Phoneme → viseme mapping.

Class order (must match ``protocol.rs`` / ``src/viseme.rs`` and the README):

    index 0  aa_ah     wide vertical jaw drop   AA AH AE AY AW
    index 1  ee_ih     wide lateral grin        IY IH EY
    index 2  oh_ou     medium circular O        AO OW OY
    index 3  oo_w      pursed tight tunnel      UW UH W
    index 4  mbp       tight closed/puckered    M B P
    index 5  fv        top teeth on lower lip   F V
    index 6  s_z       clenched teeth           S Z SH ZH CH JH
    index 7  d_t_n     tongue tapping ridge     D T N K G NG
    index 8  l_r       curved tongue            L R ER
    index 9  rest      silence                  sil sp spn (only when classes == 10)

Phones not in the articulation table are mapped by visual/acoustic proximity:

- /ə/ (ax) joins AH → aa_ah; /h/ (hh/hv) is an open tract → aa_ah; glottal
  stop (q) → aa_ah.
- /j/ (y) is a high-front glide → ee_ih.
- /θ/ /ð/ (th/dh) show the tongue tip between parted teeth → d_t_n.
- closures (pcl/bcl/tcl/dcl/kcl/gcl) follow their release.
- Unknown phones map to the neutral-open ``aa_ah`` rather than ``rest`` — an
  unknown phone is usually speech, and labelling voiced audio as silence
  teaches the model to close the mouth mid-utterance.
"""

VISEMES = [
    "aa_ah", "ee_ih", "oh_ou", "oo_w", "mbp", "fv", "s_z", "d_t_n", "l_r",
]
REST = "rest"

# Silence/short-pause markers. Their boundaries come from word-level CTC
# timings (trustworthy), unlike within-word phoneme splits (an even spread),
# so boundary-margin dropping should skip around these.
SILENCE_PHONES = {"sil", "h#", "pau", "epi", "sp", "spn"}

# TIMIT / ARPAbet phone → viseme name.
PHONE_TO_VISEME = {
    # silence / closures / short pauses
    "sil": REST,
    "h#": REST,
    "pau": REST,
    "epi": REST,
    "sp": REST,
    "spn": REST,
    # wide jaw drop — open/central vowels
    "aa": "aa_ah",  # /ɑː/
    "ah": "aa_ah",  # /ʌ/
    "ae": "aa_ah",  # /æ/
    "eh": "aa_ah",  # /ɛ/ — not in the table; medium jaw drop, no grin
    "ay": "aa_ah",  # /aɪ/
    "aw": "aa_ah",  # /aʊ/
    "ax": "aa_ah",  # /ə/ (AH family)
    "ax-h": "aa_ah",
    "hh": "aa_ah",  # /h/ — open tract
    "hv": "aa_ah",
    "q": "aa_ah",  # glottal stop
    # lateral grin — high-front vowels
    "iy": "ee_ih",  # /iː/
    "ih": "ee_ih",  # /ɪ/
    "ix": "ee_ih",  # reduced /ɪ/
    "ey": "ee_ih",  # /eɪ/
    "y": "ee_ih",  # /j/
    # circular O — rounded mid vowels
    "ao": "oh_ou",  # /ɔ/
    "ow": "oh_ou",  # /oʊ/
    "oy": "oh_ou",  # /ɔɪ/
    # pursed tunnel — rounded high vowels + glide
    "uw": "oo_w",  # /uː/
    "uh": "oo_w",  # /ʊ/
    "ux": "oo_w",
    "w": "oo_w",
    # closed/puckered — bilabials
    "m": "mbp",
    "b": "mbp",
    "p": "mbp",
    "em": "mbp",
    "bcl": "mbp",
    "pcl": "mbp",
    # labiodental fricatives
    "f": "fv",
    "v": "fv",
    # clenched teeth — sibilants & postalveolars
    "s": "s_z",
    "z": "s_z",
    "sh": "s_z",
    "zh": "s_z",
    "ch": "s_z",
    "jh": "s_z",
    # tongue to ridge — alveolar & velar stops, interdentals
    "d": "d_t_n",
    "t": "d_t_n",
    "n": "d_t_n",
    "en": "d_t_n",
    "dx": "d_t_n",
    "nx": "d_t_n",
    "k": "d_t_n",
    "g": "d_t_n",
    "ng": "d_t_n",
    "dcl": "d_t_n",
    "tcl": "d_t_n",
    "kcl": "d_t_n",
    "gcl": "d_t_n",
    "th": "d_t_n",  # /θ/ tongue tip between parted teeth
    "dh": "d_t_n",  # /ð/
    # curved tongue — liquids
    "l": "l_r",
    "el": "l_r",
    "r": "l_r",
    "er": "l_r",  # /ɚ/
    "axr": "l_r",
}


def phone_to_viseme(phone: str) -> str:
    # Unknown phones are voiced more often than not → neutral-open, not rest.
    return PHONE_TO_VISEME.get(phone, "aa_ah")


def viseme_to_index(name: str, classes: int):
    """Map a viseme name to its class index.

    Returns ``None`` for rest when ``classes == 9`` (rest frames are dropped so
    the RMS silence gate handles them at inference).
    """
    if name == REST:
        return classes - 1 if classes == 10 else None
    return VISEMES.index(name)
