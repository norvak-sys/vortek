"""CA08: Selbstbeschreibung und Systemkontext, deterministisch und ohne Modell.

Beantwortet werden nur informative Fragen ueber VORTEK selbst und das statische Inventar dieses Rechners.
Alles andere (Aktionen, sensible Daten, Messwerte, Allgemeinwissen) liefert `None` und laeuft unveraendert
ueber den bisherigen Pfad; dort gelten dessen Berechtigungen. Die Antworten entstehen ausschliesslich aus
`self_description.v1.json`, dem gemeldeten Laufzeitzustand und dem Betriebssystem-Inventar; unbekannt bleibt
unbekannt. Sie werden lokal erzeugt und nie an ein Modell oder einen Anbieter gegeben.
"""

from __future__ import annotations

import json
import os
import platform
import re
import unicodedata
from dataclasses import dataclass
from pathlib import Path
from typing import Any, Callable

DESCRIPTION_PATH = Path(__file__).with_name("self_description.v1.json")


def load_description() -> dict[str, Any]:
    return json.loads(DESCRIPTION_PATH.read_text(encoding="utf-8"))


@dataclass(frozen=True)
class Query:
    kind: str
    subject: str | None = None
    heard: str | None = None

    @property
    def topic(self) -> str:
        return f"{self.kind}:{self.subject}" if self.subject else self.kind


def _normalize(text: Any) -> str:
    if not isinstance(text, str) or len(text) > 512:
        return ""
    lowered = unicodedata.normalize("NFC", text).lower()
    return re.sub(r"\s+", " ", re.sub(r"[?!.,;:\"„“]+", " ", lowered)).strip()


_LEAD = re.compile(r"^(?:(?:hallo|hey|hi|ok|okay|und|also|sag mal|sag mir|weißt du|vortek|jarvis) )+")
_FILLER = re.compile(r"\b(eigentlich|denn|mal|bitte|so|genau|überhaupt) ")

_SELF: tuple[tuple[str, str], ...] = (
    ("identity", r"(wer|was) bist du|wie heißt du|wie ist dein name|(wer|was) ist vortek|wer bist du und .+|"
                 r"stell dich( kurz)? vor|(erzähl( mir)?|was weißt du)( kurz)?( etwas| was)? über (dich|vortek)( selbst)?|"
                 r"(zu )?welche[ms] projekt gehörst du( zu)?|wer hat dich (entwickelt|gebaut|programmiert|erschaffen)|"
                 r"für wen arbeitest du|was ist deine aufgabe"),
    ("capabilities", r"was kannst du( alles| schon| für mich| machen| tun)*|welche (fähigkeiten|funktionen) hast du|"
                     r"wobei kannst du( mir)? helfen|wie kannst du mir helfen"),
    ("limits", r"was kannst du( noch)? nicht( machen| tun)?|welche grenzen hast du|was darfst du( nicht)?( machen| tun)?|"
               r"(kannst|darfst) du( auch)?( meinen| den| mein)? (pc|rechner|computer|programme|apps|dateien|geräte)"
               r" (steuern|öffnen|starten|bedienen|lesen|ändern|löschen)|"
               r"kannst du( \w+){0,2} (ins|im) internet( \w+){0,2}|kannst du dir( etwas| dinge| sachen) merken|"
               r"(siehst du|kannst du) (mich|meinen bildschirm|meine kamera)( sehen)?"),
    ("models", r"(welches|was für ein) (sprach)?modell (nutzt|verwendest|benutzt|hast|bist) du|"
               r"(welches|was für ein) (sprach)?modell läuft( bei dir)?|welche (komponenten|modelle) (sind|laufen)( \w+){0,2}|"
               r"(welche|was für eine) stimme (nutzt|hast|verwendest) du|woraus bestehst du|wie funktionierst du"),
    ("mode", r"läufst du (lokal|in der cloud|online|offline)|"
             r"bist du( gerade)? (online|offline|lokal|mit dem internet verbunden|in der cloud)|"
             r"(in )?welche[mn] (betriebs)?modus( bist du| läufst du| ist aktiv)?|"
             r"welche[rn]? (anbieter|provider) (nutzt|verwendest) du|(nutzt|verwendest) du (die cloud|nvidia)"),
    ("data", r"(schickst|sendest|gibst|überträgst) du (meine )?(daten|gespräche|fragen)( \w+){0,4}|"
             r"(bleiben|bleibt) (meine daten|alles|das) (lokal|auf dem rechner|auf diesem rechner)|"
             r"wo (werden|landen) meine daten( \w+)?"),
    ("version", r"welche version (bist|hast) du"),
)

# Verbesserungswuensche an VORTEK selbst, nicht an Windows, Spiele oder die eigenen Sachen.
_IMPROVE = re.compile(
    r"\b(dich|dir|vortek)\b( \w+){0,3} (verbesser|weiterentwick|erweiter|ausbau|beibring|einbau)\w*|"
    r"\b(verbesser|weiterentwick|erweiter)\w*( wir)? (dich|vortek)\b|\bbei dir (verbesser|einbau|ergänz)\w*|"
    r"\bwas fehlt dir\b|\bdeine weiterentwicklung\b"
)
_NEXT_UPDATE = re.compile(r"\b(das|dein|fürs|für das|im|beim) nächste[sn]? (update|version)\b(?! von (?!dir|vortek))")
_NOT_ABOUT_SELF = re.compile(r"\b(windows|treiber|spiel\w*|handy|app|firmware|bios|mein\w*)\b")

_SUBJECTS: tuple[tuple[str, str], ...] = (
    ("gpu", r"grafikkarte|graphikkarte|graka|gpu|bildschirmkarte|videokarte|grafikchip|grafikprozessor|"
            r"vram|grafikspeicher|videospeicher"),
    ("cpu", r"cpu|prozessor"),
    ("ram", r"ram|arbeitsspeicher|hauptspeicher"),
    ("os", r"betriebssystem|windows"),
    ("overview", r"pc|rechner|computer|hardware|system"),
)
_OWN = re.compile(r"\b(mein|meine|meinen|meinem|meiner|meines)\b|\b(habe|hab) ich\b|\bich (habe|hab)\b|"
                  r"\b(hast|nutzt|läufst) du\b|\bdu (läufst|nutzt|hast)\b|\bverbaut\b|\b(dieser|diesem|diesen) (pc|rechner|computer)\b")
_INFO = re.compile(r"^(was weißt du|welche[rsmn]?|was für|wie viele?|wieviel|wie groß|kennst du|nenn\w*|"
                   r"erzähl\w*( mir)? (etwas|was) über|wie heißt|was ist( \w+)? (in|mein\w*)|was steckt|was habe?|zeig\w*|"
                   r"beschreib\w*|hast du (infos|informationen|daten)|auf (welche[mr]|was für (einem|einer)))\b")
# Nur Formen, die der bisherige Gespraechspfad sonst als Systemzugriff ablehnt.
_OPINION = re.compile(r"^(was hältst du von|wie gut ist|wie funktioniert|taugt|wie findest du)\b")
_ACTION = re.compile(r"\b(öffne\w*|start\w*|beende\w*|schließ\w*|schalte?\w*|lösch\w*|installier\w*|änder\w*|stelle?|"
                     r"erhöh\w*|senk\w*|übertakt\w*|deaktivier\w*|aktivier\w*|führ\w*|send\w*|schick\w*|kill\w*|"
                     r"neustart\w*|fahr\w*|mache?|formatier\w*|kauf\w*)\b")
_SENSITIVE = re.compile(r"\b(passw\w*|kennwort\w*|schlüssel\w*|api|token\w*|ip|mac|seriennummer\w*|benutzer\w*|datei\w*|"
                        r"ordner\w*|prozesse?n?|verlauf|browser\w*|mails?|kontakte?|standort|adresse\w*|lizenz\w*|key\w*)\b")
# Messwerte gehoeren der signierten Telemetrie.
_MEASURED = re.compile(r"\b(temperatur\w*|warm|heiß|heiss|kalt|auslastung|ausgelastet|frei\w*|belegt|übrig|lüfter|"
                       r"verbrauch\w*|watt|takt\w*|voll|spiele\w*|gut zum)\b|\bhabe? ich noch\b")
_WHY = {"warum", "warum nicht", "und warum", "und warum nicht", "wieso", "wieso nicht", "weshalb nicht"}


# Wahrscheinlich verhoert: nur wenn der ganze Satz eine klare Bitte ist und genau ein Zeichen abweicht.
# Es wird nachgefragt, nie ersetzt. (Rahmen, erwartetes Wort, Rueckfrage)
_MISHEARD: tuple[tuple[re.Pattern[str], str, str], ...] = (
    (re.compile(r"(?:erzähl\w*|sag|kennst du)(?: mir| uns)?(?: noch)?(?: mal)? einen (\w{4})"), "witz", "einen Witz"),
)


def _misheard(text: str) -> Query | None:
    for frame, word, _ in _MISHEARD:
        match = frame.fullmatch(text)
        heard = match.group(1) if match else ""
        if heard and len(heard) == len(word) and sum(a != b for a, b in zip(heard, word)) == 1:
            return Query("clarify", word, heard)
    return None


# --------------------------------------------------------------- Absicht: wer spricht hier
# Bausteine statt einzelner Saetze; immer die ganze Aeusserung, damit "mit wem rede ich am besten ueber
# Steuern" beim Modell bleibt.
_ASIDE = re.compile(r"\b(jetzt|hier|da|nochmal|noch|gerade|wirklich|überhaupt|genau|eigentlich|mal|denn|bitte) ")
_INTERLOCUTOR = (
    r"mit wem (spreche|rede) ich|mit wem ich (spreche|rede)|mit wem unterhalte ich mich|"
    r"mit wem (habe|hab) ich( es)? (zu tun|das vergnügen)|(wer|wen) (habe|hab) ich (dran|vor mir)|"
    r"wer (spricht|redet)( mit mir)?"
)
_NAMING = (
    r"wie (heißt|nennst) du( dich)?|wie (nennt man|soll ich|darf ich|kann ich) dich( nennen)?|"
    r"(wie ist|wie lautet|nenn mir|verrat mir)? ?dein(en)? name(n)?|hast du( einen)? namen"
)
_ARE_YOU = re.compile(r"(?:bist|heißt) du(?: nicht| der| die| ein| eine)* (?P<name>[\wäöüß]+)|"
                      r"du bist(?: doch)? (?P<claim>[\wäöüß]+)(?: oder(?: nicht)?)?")


def _who(plain: str, assistants: frozenset[str]) -> Query | None:
    text = _ASIDE.sub("", plain + " ").strip()
    if re.fullmatch(_INTERLOCUTOR, text) or re.fullmatch(_NAMING, text):
        return Query("identity")
    match = _ARE_YOU.fullmatch(text)
    name = (match.group("name") or match.group("claim")) if match else None
    if name == "jarvis":
        return Query("former_name")
    if name == "vortek":
        return Query("identity")
    return Query("other_name") if name in assistants else None


# ------------------------------------------------------------- Absicht: Gespraechsanfang
def _asks_for_first(plain: str) -> bool:
    return (bool(re.search(r"\b(allererste\w*|erste[snr]?|zuerst|am anfang|anfangs)\b", plain))
            and bool(re.search(r"\b(frage|gefragt|gesagt)\b", plain))
            and bool(re.search(r"\b(ich|meine)\b", plain)))


def _subject_of(text: str) -> str | None:
    for subject, terms in _SUBJECTS:
        if re.search(rf"\b({terms})\b", text):
            return subject
    return None


# "die/der/sie" nach einer Hardware-Antwort: nur ganze Saetze dieser Form.
_PURPOSE = r"(?: (?:für|zum) [\wäöüß ]{1,30})?"
_PRONOUN = re.compile(
    r"(?:und )?(?:wie (?:gut|schnell|stark|alt) ist (?:die|der|das|sie|er|es)|"
    r"(?:reicht|taugt) (?:die|der|das|sie|er|es)(?: aus| noch)?" + _PURPOSE + "|"
    r"ist (?:die|der|sie|er) (?:gut|schnell|stark)(?: genug)?" + _PURPOSE + "|"
    r"was hältst du (?:davon|von (?:der|dem|ihr|ihm)))"
)


def _follow_up(text: str, topic: str | None) -> Query | None:
    if not topic:
        return None
    kind, _, previous = topic.partition(":")
    if kind in ("limits", "capabilities", "improve") and text in _WHY:
        return Query("why_not")
    if kind == "capabilities" and text in ("und was nicht", "was nicht", "und was kannst du nicht"):
        return Query("limits")
    if kind == "clarify" and previous == "speicher" and len(text.split()) <= 4:
        subject = _subject_of(text)
        return Query("hardware", subject) if subject in ("ram", "gpu") else None
    if kind not in ("hardware", "opinion"):
        return None
    if _PRONOUN.fullmatch(_FILLER.sub("", text + " ").strip()):
        return Query("opinion", previous)
    if len(text.split()) > 7 or not text.startswith(("und ", "wie viel", "was ist mit ")):
        return None
    if _ACTION.search(text) or _SENSITIVE.search(text) or _MEASURED.search(text):
        return None
    if re.search(r"\bspeicher\b", text) and previous == "gpu":
        return Query("hardware", "gpu")
    if re.search(r"\bspeicher\b", text) and previous != "ram":
        return Query("clarify", "speicher")
    subject = _subject_of(text)
    return Query("hardware", subject) if subject else None


def classify(utterance: str, topic: str | None = None,
             assistants: frozenset[str] = frozenset()) -> Query | None:
    """`topic` ist das Thema der unmittelbar vorherigen Antwort; ohne es gibt es keine Folgefragen."""
    text = _normalize(utterance)
    if not text:
        return None
    follow = _follow_up(text, topic) or _misheard(text)
    if follow:
        return follow
    plain = _FILLER.sub("", _LEAD.sub("", text) + " ").strip()
    who = _who(plain, assistants)
    if who:
        return who
    if _asks_for_first(plain):
        return Query("first_question")
    for kind, pattern in _SELF:
        if re.fullmatch(pattern, plain):
            return Query(kind)
    if re.search(r"\brtdi\b", plain):
        return Query("rtdi")
    if not _NOT_ABOUT_SELF.search(plain) and (
        _IMPROVE.search(plain)
        or (_NEXT_UPDATE.search(plain) and re.search(r"\b(du|dein\w*|vortek|wir)\b", plain))
    ):
        return Query("improve")
    subject = _subject_of(plain)
    if subject is None or _ACTION.search(plain) or _SENSITIVE.search(plain) or _MEASURED.search(plain):
        return None
    if not _OWN.search(plain):
        return None
    if _INFO.search(plain):
        return Query("hardware", subject)
    return Query("opinion", subject) if _OPINION.search(plain) else None


# --------------------------------------------------------------- Inventar
def _cpu_name() -> str | None:
    if os.name != "nt":
        return None
    try:
        import winreg

        with winreg.OpenKey(winreg.HKEY_LOCAL_MACHINE, r"HARDWARE\DESCRIPTION\System\CentralProcessor\0") as key:
            raw = str(winreg.QueryValueEx(key, "ProcessorNameString")[0])
    except OSError:
        return None
    cleaned = re.sub(r"\((R|TM)\)|@.*$|\b\d+(st|nd|rd|th) Gen\b|\bCPU\b|\bProcessor\b", " ", raw)
    return re.sub(r"\s+", " ", cleaned).strip() or None


def _os_name() -> str | None:
    release, version = platform.release(), platform.version()
    if platform.system() != "Windows":
        return platform.system() or None
    build = version.rsplit(".", 1)[-1]
    if build.isdigit() and int(build) >= 22000:
        release = "11"
    return f"Windows {release} (Build {build})"


def read_inventory(gpu_probe: Callable[[], dict[str, Any]], memory_probe: Callable[[], dict[str, Any]]) -> dict[str, Any]:
    """Statisches Inventar ueber die vorhandenen Plattform-Proben; fehlende Angaben bleiben `None`."""
    try:
        gpu = gpu_probe() or {}
    except Exception:  # noqa: BLE001 - fehlende Daten werden benannt, nie ersetzt
        gpu = {}
    try:
        memory = memory_probe() or {}
    except Exception:  # noqa: BLE001
        memory = {}
    total_mb, vram_mb = memory.get("total_mb"), gpu.get("vram_total_mb")
    return {
        "cpu_name": _cpu_name(),
        "cpu_threads": os.cpu_count(),
        "ram_total_gb": round(total_mb / 1024) if total_mb else None,
        "gpu_name": gpu.get("name") if gpu.get("available") else None,
        "vram_total_gb": round(vram_mb / 1024) if gpu.get("available") and vram_mb else None,
        "os": _os_name(),
    }


# --------------------------------------------------------------- Antworten
def _join(items: list[str]) -> str:
    return items[0] if len(items) == 1 else ", ".join(items[:-1]) + " und " + items[-1]


def _hardware_line(subject: str, inv: dict[str, Any]) -> str | None:
    if subject == "gpu" and inv.get("gpu_name"):
        memory = f" mit {inv['vram_total_gb']} Gigabyte Grafikspeicher" if inv.get("vram_total_gb") else ""
        return f"Deine Grafikkarte ist eine {inv['gpu_name']}{memory}."
    if subject == "cpu" and inv.get("cpu_name"):
        threads = f" mit {inv['cpu_threads']} logischen Kernen" if inv.get("cpu_threads") else ""
        return f"Dein Prozessor ist ein {inv['cpu_name']}{threads}."
    if subject == "ram" and inv.get("ram_total_gb"):
        return f"Dein Rechner hat {inv['ram_total_gb']} Gigabyte Arbeitsspeicher."
    if subject == "os" and inv.get("os"):
        return f"Auf diesem Rechner läuft {inv['os']}."
    return None


_HARDWARE_NAMES = {"gpu": "die Grafikkarte", "cpu": "den Prozessor", "ram": "die Größe des Arbeitsspeichers",
                   "os": "das Betriebssystem"}


def _hardware(subject: str, inv: dict[str, Any]) -> str:
    subjects = ("cpu", "gpu", "ram", "os") if subject == "overview" else (subject,)
    lines = [line for line in (_hardware_line(s, inv) for s in subjects) if line]
    missing = [_HARDWARE_NAMES[s] for s in subjects if not _hardware_line(s, inv)]
    if missing:
        lines.append(f"Angaben über {_join(missing)} kann ich nicht ermitteln.")
    return " ".join(lines)


def _mode(state: dict[str, Any]) -> str:
    routing = state.get("routing")
    mode = routing.get("mode") if isinstance(routing, dict) else None
    if mode not in ("local", "hybrid", "cloud"):
        return "Den Betriebsmodus kann ich gerade nicht ermitteln."
    if mode == "local":
        return "Ich laufe im Modus LOCAL. Deine Fragen gehen an keinen Cloud-Anbieter."
    if routing.get("cloud_consent") is not True:
        return f"Ich laufe im Modus {mode.upper()} ohne Cloud-Freigabe. Deine Fragen bleiben auf diesem Rechner."
    cloud = [p for p in routing.get("providers") or [] if p.get("provider_class") == "cloud"]
    name = cloud[0].get("name") if cloud else "einen Cloud-Anbieter"
    return (f"Ich laufe im Modus {mode.upper()} mit erteilter Cloud-Freigabe. Gesprochene Fragen können an {name} gehen. "
            "Auskünfte über diesen Rechner und über mich erzeuge ich lokal.")


def answer(query: Query, *, inventory: dict[str, Any], state: dict[str, Any],
           description: dict[str, Any] | None = None) -> str:
    desc = description or load_description()
    kind = query.kind
    if kind == "hardware":
        return _hardware(query.subject or "overview", inventory)
    if kind == "opinion":
        return (_hardware(query.subject or "overview", inventory)
                + " Mehr als solche Eckdaten lese ich nicht aus; bewerten kann ich sie nicht verlässlich.")
    if kind == "identity":
        return desc["identity"]["statement"]
    if kind == "former_name":
        return desc["identity"]["former_name"]
    if kind == "other_name":
        return f"Nein. {desc['identity']['statement']}"
    if kind == "first_question":
        first = state.get("first_question")
        return (f"Deine erste Frage in diesem Gespräch war: „{first}“" if first
                else "Vor dieser Frage habe ich in diesem Gespräch noch keine von dir beantwortet.")
    if kind == "capabilities":
        return f"Ich kann {_join(desc['capabilities'])}."
    if kind == "limits":
        return f"Nicht möglich ist mir: {_join([item['title'] for item in desc['limits']])}."
    if kind == "why_not":
        return " ".join(dict.fromkeys(item["why"] for item in desc["limits"][:3]))
    if kind == "models":
        model = state.get("local_model")
        profile = state.get("voice_profile")
        voice = desc["voices"].get(profile, profile) if profile else None
        return (f"Lokal antwortet {model} über Ollama. " if model else "Das lokale Modell ist gerade nicht ermittelbar. ") + (
            f"Meine Stimme ist {voice}, " if voice else "Die Stimme ist nicht ermittelbar, ") + (
            f"und zum Verstehen nutze ich {desc['speech_recognition']}.")
    if kind in ("mode", "data"):
        return _mode(state)
    if kind == "version":
        return (f"Eine Produktversion führe ich nicht. Meine Selbstbeschreibung hat die Version {desc['version']} "
                f"vom {desc['stand']}.")
    if kind == "clarify" and query.subject == "speicher":
        return "Meinst du den Arbeitsspeicher oder den Grafikspeicher?"
    if kind == "clarify":
        phrase = next(question for _, word, question in _MISHEARD if word == query.subject)
        return (f"Ich habe „{(query.heard or '').capitalize()}“ verstanden. Meintest du {phrase}? "
                "Dann sag es bitte noch einmal.")
    if kind == "rtdi":
        return desc["rtdi"]
    if kind == "improve":
        return (f"Einen offiziellen Fahrplan kenne ich nicht. Offen sind aus meiner Sicht: {_join(desc['open_points'])}. "
                "Womit soll es weitergehen?")
    raise ValueError("awareness_kind_unknown")


class Awareness:
    """Bindet Klassifikation und Antwort an die Laufzeit: Inventar einmal gelesen, Zustand je Frage."""

    def __init__(self, *, inventory: Callable[[], dict[str, Any]], state: Callable[[], dict[str, Any]]) -> None:
        self._read_inventory = inventory
        self._state = state
        self._inventory: dict[str, Any] | None = None
        self._description = load_description()

    def classify(self, utterance: str, topic: str | None = None) -> Query | None:
        return classify(utterance, topic, frozenset(self._description["other_assistants"]))

    def answer(self, query: Query, *, first_question: str | None = None) -> str:
        inventory: dict[str, Any] = {}
        state: dict[str, Any] = {}
        if query.kind in ("hardware", "opinion"):
            if self._inventory is None:
                self._inventory = self._read_inventory()
            inventory = self._inventory
        elif query.kind in ("models", "mode", "data"):
            state = self._state()
        elif query.kind == "first_question":
            state = {"first_question": first_question}
        return answer(query, inventory=inventory, state=state, description=self._description)
