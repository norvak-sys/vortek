// FERRUM U01 prototype · deterministic demo brain
// No model weights, no network. It only answers from the verified synthetic payload and local rules.

const fmtInt = (v) => Math.round(Number(v)).toLocaleString('de-DE');
const fmt1 = (v) => Number(v).toLocaleString('de-DE', { minimumFractionDigits: 1, maximumFractionDigits: 1 });

const AIRFLOW_ALIASES = [
  { re: /\b(silent|leise|still)\b/, mode: 'Silent', label: 'Silent' },
  { re: /\b(auto|automatik|automatisch)\b/, mode: 'Auto', label: 'Auto' },
  { re: /\b(boost|max|maximum|vollgas)\b/, mode: 'Boost', label: 'Boost' },
];

function approvalForAirflow(mode) {
  return {
    type: 'airflow.setMode',
    mode,
    tool: 'airflow.setMode',
    approvalText: `Aktion: Airflow-Modus → „${mode}“ (synthetische Demo). Wirkung: nur die Anzeige in diesem Prototyp, keine echte Hardware. Die Freigabe gilt einmalig für diese Aktion.`,
  };
}

function approvalForGaming() {
  return {
    type: 'gaming.setMode',
    mode: 'Fokus',
    tool: 'gaming.setMode',
    approvalText: 'Aktion: Gaming-Profil → „Fokus“ (synthetische Demo). Wirkung: nur die Anzeige in diesem Prototyp, keine echte Hardware. Die Freigabe gilt einmalig für diese Aktion.',
  };
}

export function createDemoBrain({ getPayload, verifyFresh, canUseGateway, wantsFreeText }) {
  function statusText() {
    const p = getPayload();
    if (!p) return 'Es liegt noch kein gültiges Telemetriepaket vor. Warte kurz auf den nächsten Takt oder prüfe die Signatur.';
    return [
      `Synthetischer Systemstatus (letztes gültiges Paket): CPU ${fmtInt(p.cpuLoadPct)} %, GPU ${fmtInt(p.gpuLoadPct)} %, VRAM ${fmt1(p.vramUsedGb)} von ${fmtInt(p.vramTotalGb)} GB, RAM ${fmt1(p.ramUsedGb)} von ${fmtInt(p.ramTotalGb)} GB.`,
      `Temperaturen: CPU ${fmtInt(p.cpuTempC)} °C, GPU ${fmtInt(p.gpuTempC)} °C. Airflow „${p.airflowMode}“ mit ${fmtInt(p.airflowRpm)} U/min. Gaming: ${p.gamingState}.`,
      'Alle Werte sind synthetische Demo-Daten aus dem lokalen Browser-Bus.',
    ].join('\n');
  }

  function helpText() {
    return [
      'Der Demo-Brain versteht in diesem Prototyp:',
      '• „Status“ – letztes gültiges Synthetik-Paket zusammenfassen.',
      '• „Signatur prüfen“ – ein frisches Paket mit ECDSA P-256, TTL 5 s und Sequenzschutz verifizieren.',
      '• „Airflow auf Silent/Auto/Boost“ – Änderung vorschlagen; ausgeführt wird sie nur nach deiner Freigabe (Demo-Effekt).',
      '• „Fokusmodus“ – Gaming-Profil „Fokus“ vorschlagen, ebenfalls mit Freigabe.',
      '• „Demo-Tour“ – Assistentenzustände und Freigabefluss vorführen.',
      '',
      'Nicht angeschlossen: Wetter, Nachrichten, E-Mail, Kalender, Dateien oder Systemsteuerung. Freie Fragen gehen an JARVIS oder das lokale Gateway; ohne beides bleibt der Demo-Brain aktiv und zeigt den Zustand Offline.',
    ].join('\n');
  }

  async function respond(raw) {
    const text = String(raw ?? '').trim();
    const q = text.toLowerCase();
    if (!q) return { kind: 'text', text: '' };

    // 1 · guided demo
    if (/\b(demo.?tour|tour|rundgang)\b/.test(q)) {
      return { kind: 'tour' };
    }

    // 2 · explicit verification request
    const verifyIntent = /(signatur|telemetrie|paket|feed).*(prüf|test|gültig|manipul|replay|ttl|abgelaufen|verifizier)|(prüf|test|manipul|replay|verifizier).*(signatur|telemetrie|paket|feed)/.test(q);
    if (verifyIntent) {
      const res = await verifyFresh();
      if (!res) {
        return {
          kind: 'text',
          text: 'Die Telemetrie-Schnittstelle ist in diesem Browser nicht verfügbar (WebCrypto fehlt). Ohne Signaturprüfung kann ich kein Paket bestätigen.',
        };
      }
      if (res.ok) {
        return {
          kind: 'text',
          tool: 'telemetry.verify',
          text: `Frisches Paket Seq ${res.seq}: gültig. Die ECDSA-P-256/SHA-256-Signatur stimmt, das Alter lag bei der Prüfung unter der TTL von 5 s und die Sequenz ist neu. Hinweis: Der Schlüssel ist ein Sitzungsschlüssel der Demo, kein produktiver J04-Schlüssel.`,
        };
      }
      return {
        kind: 'text',
        tool: 'telemetry.verify',
        text: `Prüfung fehlgeschlagen: ${res.reason}. ${res.detail}`,
      };
    }

    const saysHow = /^(was|wie|warum|wieso|welche|welcher|erklär)/.test(q)
      && !/(kannst|bitte|schalte|stell|setz|mach|aktiviere|wechsle)/.test(q);

    // 3 · airflow proposal (approval-gated demo action)
    const airflowWord = /\b(airflow|lüftung|kühlung|lüfter)\b/.test(q);
    if (airflowWord && !saysHow) {
      const alias = AIRFLOW_ALIASES.find((a) => a.re.test(q));
      if (alias) {
        const p = getPayload();
        const current = p?.airflowMode;
        if (current === alias.mode) {
          return { kind: 'text', text: `Airflow steht bereits auf „${alias.mode}“. Es ist nichts zu tun.` };
        }
        return {
          kind: 'approval',
          tool: 'airflow.setMode',
          action: approvalForAirflow(alias.mode),
          text: `Vorschlag: Airflow auf „${alias.mode}“ stellen. Das ist eine synthetische Demo-Aktion und braucht deine einmalige Freigabe.`,
        };
      }
    }

    // 4 · gaming focus profile (approval-gated demo action)
    const gamingIntent = /\b(fokusmodus|fokus-modus|fokus modus|fokusprofil|gaming[- ]profil|gaming[- ]fokus)\b/.test(q)
      || /(gaming|fokus).*(einschalten|aktivieren|einstellen|setzen|starten|\ban\b)/.test(q);
    if (gamingIntent && !saysHow) {
      const p = getPayload();
      if (p?.gamingState === 'Fokus') {
        return { kind: 'text', text: 'Das Gaming-Profil „Fokus“ ist bereits aktiv (synthetische Demo).' };
      }
      return {
        kind: 'approval',
        tool: 'gaming.setMode',
        action: approvalForGaming(),
        text: 'Vorschlag: Gaming-Profil „Fokus“ aktivieren. Das ist eine synthetische Demo-Aktion und braucht deine einmalige Freigabe.',
      };
    }

    // 5 · status
    if (/\b(status|systemstatus|systemzustand|lage|überblick|auslastung)\b/.test(q)
      || /\bwie (läuft|geht).*(system|rechner|pc)\b/.test(q)) {
      return { kind: 'text', text: statusText() };
    }

    // 6 · time / date
    if (/\b(uhrzeit|wie spät|datum|welcher tag|welcher wochentag|welches datum)\b/.test(q)) {
      const now = new Date().toLocaleString('de-DE', {
        weekday: 'long', day: '2-digit', month: 'long', year: 'numeric', hour: '2-digit', minute: '2-digit',
      });
      return { kind: 'text', text: `Systemzeit dieses Browsers: ${now} Uhr.` };
    }

    // 7 · identity / model transparency
    if (/\b(wer bist du|was bist du|wie heißt du|dein name|identität)\b/.test(q)) {
      return {
        kind: 'text',
        text: 'Ich bin FERRUM-01, der Assistent in diesem eigenständigen U04-Demo-Prototyp. Ich bin kein OpenUltron-Fork und kein Sprachmodell: Der Demo-Brain besteht aus lokalen Regeln. Freie Antworten kommen aus dem lokalen Gateway, wenn es verbunden ist.',
      };
    }
    if (/\b(welches modell|welchen provider|nutzt du (ein )?modell|bist du (eine )?ki|bist du ein llm|künstliche intelligenz|provider|gateway)\b/.test(q)) {
      const gatewayOn = canUseGateway();
      return {
        kind: 'text',
        text: gatewayOn
          ? 'Das lokale Gateway ist verbunden. Deine freien Fragen gehen an den OpenAI-kompatiblen Endpunkt auf 127.0.0.1; Status-, Signatur- und Freigabe-Befehle bleiben lokal im Demo-Brain. Werkzeuge hat das Gateway in diesem Prototyp nicht.'
          : 'Das lokale Gateway ist gerade nicht verbunden. Der deterministische Demo-Brain bleibt aktiv. Starte die Demo mit scripts/start-demo.ps1 oder scripts/start-demo.sh, damit freie Fragen an das Gateway gehen.',
      };
    }

    // 8 · capabilities
    if (/\b(hilfe|help|was kannst du|fähigkeiten|befehle|funktionen)\b/.test(q)) {
      return { kind: 'text', text: helpText() };
    }

    // 9 · politeness
    if (/^(danke|dankeschön|merci)\b/.test(q)) {
      return { kind: 'text', text: 'Gern. Wenn du die Schnittstelle testen möchtest, schreibe „Signatur prüfen“.' };
    }
    if (/^(hallo|hi|hey|moin|servus|guten (morgen|tag|abend))\b/.test(q)) {
      return { kind: 'text', text: 'Hallo. FERRUM-Demo-Brain ist lokal bereit. Frage nach „Status“ oder starte die „Demo-Tour“.' };
    }

    // 10 · explicitly unavailable live services
    if (/\b(wetter|nachrichten|news|e-?mail|kalender|internet|websuche|recherchier)\b/.test(q)) {
      return {
        kind: 'text',
        text: 'Dafür ist der Cloud-Prototyp nicht angeschlossen: Es gibt hier keine Live-Daten, keine Konten und keinen Internetzugriff. In der Zielarchitektur kommen Wetter, Suche und Kalender als Werkzeuge mit klaren Berechtigungen und Freigaben dazu.',
      };
    }

    // 11 · unavailable system actions
    if (/\b(öffne|starte|schließe|lösche|fahre herunter|sperre|klick|tippe)\b/.test(q)) {
      return {
        kind: 'text',
        text: 'Systemaktionen sind im Cloud-Prototyp bewusst nicht implementiert. Der einzige ausführbare Seiteneffekt ist die Demo-Regelung für Airflow und das Gaming-Profil – jeweils mit Freigabe. Echte Systemsteuerung braucht Adapter, Rechte und Freigaben im Zweitauftrag.',
      };
    }

    // 12 · JARVIS / local gateway for open questions (offline state if none is reachable)
    if (wantsFreeText ? wantsFreeText() : canUseGateway()) {
      return { kind: 'gateway' };
    }

    return {
      kind: 'text',
      text: 'Das kann der Demo-Brain ohne Modell nicht beantworten. Er kennt nur die Prototyp-Befehle (zum Beispiel „Status“, „Signatur prüfen“ oder „Airflow auf Silent“). Für freie Antworten starte die Demo mit dem lokalen Gateway – oder gib den Schlüsselbegriff „Hilfe“ ein.',
    };
  }

  return { respond };
}
