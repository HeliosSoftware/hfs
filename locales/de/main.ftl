# Helios FHIR-Server — UI-Nachrichtenkatalog
# Gebietsschema: Deutsch (de)
#
# Verwenden Sie dieselben Schlüssel wie in `en/main.ftl` (Quell-Gebietsschema).
# Fehlende Schlüssel greifen gemäß der in crates/ui/docs/multi-language.md beschriebenen
# Fallback-Kette auf Englisch zurück.

## Marke / gemeinsame Begriffe

-app-name = Helios FHIR-Server
-org-name = Helios Software

## Seitenstruktur

app-title = { -app-name }
app-tagline = Ein schneller, versionsübergreifender FHIR-Server

nav-dashboard = Übersicht
nav-terminology = Terminologie
nav-terminology-new-window = Terminologie (wird in einem neuen Tab geöffnet)
nav-resources = Ressourcen
nav-settings = Einstellungen
nav-signout = Abmelden

## Sprachauswahl

language-label = Sprache
language-en = Englisch
language-es = Spanisch
language-de = Deutsch
user-menu-label = Kontomenü
user-anonymous = Anonymer Benutzer
user-local-hint = Authentifizierung ist deaktiviert
user-logout = Abmelden

## Startseite

home-lede = Serverseitig gerenderte, HTMX-basierte Oberfläche. Dieses Panel wird als HTML-Fragment aktualisiert.

## Statuspanel

status-last-checked = Zuletzt geprüft: { $timestamp }

## Übersicht / Status

dashboard-heading = Server-Übersicht
health-status-ok = Alle Systeme betriebsbereit
health-status-degraded = Einige Systeme sind beeinträchtigt
health-uptime = Betriebszeit: { $duration }

resource-count = { $count ->
    [one] { $count } Ressource
   *[other] { $count } Ressourcen
}

## Terminologie durchsuchen

terminology-heading = Terminologieserver
terminology-lede = Verbinden Sie HFS mit einem FHIR-Terminologieserver.
terminology-configured-heading = Terminologieserver konfiguriert
terminology-configured-body = HFS_TERMINOLOGY_SERVER verweist auf eine gültige Server-URL.
terminology-configured-open = Terminologieserver öffnen
terminology-invalid-heading = HFS_TERMINOLOGY_SERVER ist ungültig.
terminology-invalid-body = Verwenden Sie eine absolute HTTP- oder HTTPS-URL mit einem Host. Pfade und ein abschließender Schrägstrich sind zulässig. Fügen Sie keine Zugangsdaten, Abfrageparameter oder Fragmente ein.
terminology-invalid-note = Aktualisieren Sie die Umgebungsvariable und starten Sie HFS neu.
terminology-setup-heading = Terminologieserver verbinden
terminology-setup-body = Setzen Sie HFS_TERMINOLOGY_SERVER auf die Basis-URL des FHIR-Terminologieservers, den HFS verwenden soll.
terminology-setup-note = Setzen Sie die Variable in der Umgebung, die HFS startet, und starten Sie den Server danach neu.
terminology-search-label = CodeSystems und ValueSets durchsuchen
terminology-search-placeholder = z. B. 73211009, „Diabetes“, http://snomed.info/sct
terminology-display-language = Anzeigesprache
terminology-no-results = Keine passenden Konzepte gefunden.

## Allgemeine Aktionen

action-search = Suchen
action-save = Speichern
action-cancel = Abbrechen
action-back = Zurück
action-retry = Erneut versuchen

## Fehler (spiegelt den OperationOutcome-Text wider; siehe crates/ui/docs/multi-language.md §5)

error-not-found = Die angeforderte Ressource wurde nicht gefunden.
error-unauthorized = Sie sind nicht berechtigt, diese Aktion auszuführen.
error-generic = Etwas ist schiefgelaufen. Versuchen Sie es erneut.

## Generische "Nicht gefunden"-Seite (#835): ein vollständiger 404 innerhalb
## des Shells, getrennt von error-not-found (OperationOutcome-Text für
## API-Antworten).

not-found-title = Nicht gefunden
not-found-text = Diese Seite existiert nicht oder ist für Sie nicht verfügbar.

## Dashboard-Gerüst (Figma "Dashboard V1.1")

nav-section-work = Arbeit
nav-section-batch-data = Batch & Daten
nav-section-sql-on-fhir = SQL on FHIR
nav-section-server = Server
nav-section-tools = Werkzeuge

nav-home = Startseite
nav-search = Suche
nav-resource-editor = Ressourcen-Editor
nav-history-versions = Verlauf & Versionen
nav-compartments = Compartments
nav-batch-transaction = Batch / Transaktion
nav-import = Importieren
nav-export = Exportieren
nav-sql-view-definitions = View-Definitionen
nav-sql-queries = SQL-Abfragen
nav-sql-views = SQL-Views
nav-sql-export = SQL-Export
nav-capability-conformance = Capability & Konformität
nav-search-parameters = Suchparameter
nav-subscriptions = Abonnements
nav-tenants = Mandanten

## Mandantenverwaltung (/ui/tenants)

tenants-title = Mandantenverwaltung
tenants-lede = Tenants anlegen, prüfen und löschen, zwischen denen dieser Server Daten isoliert.
tenants-unavailable = Die Mandantenregistrierung ist auf diesem Speicher-Backend nicht verfügbar.
tenants-stat-total = Mandanten gesamt
tenants-stat-total-sub = { $count ->
    [one] { $count } registriert
   *[other] { $count } registriert
}
tenants-stat-resources = Gespeicherte Ressourcen
tenants-stat-resources-sub = über alle Mandanten
tenants-search-placeholder = Nach Name oder Mandanten-ID suchen…
tenants-add = Mandant hinzufügen
tenants-add-title = Einen Mandanten hinzufügen
tenants-field-id = Mandanten-ID
tenants-field-id-hint = Wird in der API verwendet (Header X-Tenant-ID, URL-Präfix, JWT-Claim).
tenants-field-name = Anzeigename (optional)
tenants-field-name-hint = Eine lesbare Bezeichnung; nicht für das Routing verwendet.
tenants-add-submit = Mandant bereitstellen
tenants-col-tenant = Mandant
tenants-col-resources = Ressourcen
tenants-col-created = Erstellt
tenants-col-actions = Aktionen
tenants-empty = Keine Mandanten gefunden.
tenants-unregistered = nicht registriert
tenants-delete = Mandant löschen
tenants-delete-confirm = Mandant „{ $id }" abmelden? Die gespeicherten Daten bleiben erhalten, sofern sie nicht über die API bereinigt werden.
tenants-row-provisioning = Wird bereitgestellt … das kann einen Moment dauern.
tenants-row-failed = Der Mandant konnte nicht bereitgestellt werden.
tenants-dismiss = Verwerfen
tenants-stat-total-sub-partial = { $count ->
    [one] { $count } registriert · Erkennung unvollständig
   *[other] { $count } registriert · Erkennung unvollständig
}
tenants-stat-resources-sub-stale = über alle Mandanten · möglicherweise veraltet
tenants-stat-pending = Wird gezählt …
tenants-stat-unavailable = Derzeit nicht verfügbar
tenants-stat-unsupported = Auf diesem Speicher nicht verfügbar
tenants-counts-pending = Ressourcen aller Mandanten werden gezählt …
tenants-counts-refreshing = Zählung wird aktualisiert; angezeigt wird der Stand von { $time }.
tenants-counts-ready = Ressourcen gezählt: { $time }.
tenants-counts-partial = Ressourcen gezählt: { $time }, aber nicht alle Mandanten konnten geprüft werden.
tenants-counts-stale = Die Zählung von { $time } ist möglicherweise veraltet: Die letzte Zählung ist fehlgeschlagen.
tenants-counts-unavailable = Ressourcenzählungen sind derzeit nicht verfügbar.
tenants-counts-unsupported = Dieser Speicher kann Ressourcen nicht pro Mandant zählen.
tenants-counts-presence = Dieser Speicher meldet, welche Mandanten Daten enthalten, nicht wie viele Ressourcen.
tenants-counts-approx-pointers = Die Zählungen sind ungefähr: Speicherzeiger, gelöschte Ressourcen eingeschlossen.
tenants-counts-approx-index = Die Zählungen stammen aus dem Suchindex und können neuen Schreibvorgängen hinterherhinken.
tenants-counts-refresh = Aktualisieren
tenants-count-pending = Wird gezählt …
tenants-count-unknown = Unbekannt
tenants-count-unsupported = Auf diesem Speicher nicht gezählt
tenants-count-unavailable = Zählung nicht verfügbar
tenants-count-present = enthält Daten
tenants-count-present-note = Enthält Daten; dieser Speicher zählt sie nicht
tenants-count-stale = möglicherweise veraltet
tenants-count-approx = ungefähr, keine exakte Zählung aktiver Ressourcen

tenant-heading = Tenants
tenant-all = Alle Tenants
tenant-search-placeholder = Tenants durchsuchen

theme-label = Farbschema
theme-light = Helles Design
theme-dark = Dunkles Design

fhir-version = FHIR { $version }
fhir-version-heading = FHIR-Version

card-resource-types = Ressourcentypen
card-resource-types-sub = verwendet für { $version }
card-stored-resources = Gespeicherte Ressourcen
card-stored-resources-sub = im aktiven Tenant
card-export-jobs = Export-Jobs
card-export-jobs-sub = laufend ({ $queued } in der Warteschlange)
card-import-jobs = Import-Jobs
card-import-jobs-sub = aktiv
card-jobs-unavailable = nicht verfügbar
card-uptime = Betriebszeit
card-uptime-sub = seit Prozessstart

chart-title = FHIR-Ressourcen im Zeitverlauf
chart-window = Zeitfenster des Diagramms
chart-pick-heading = Dargestellte Ressourcentypen
chart-pick-all = Alle Ressourcentypen anzeigen
chart-pick-filter = Typen filtern
chart-empty = Noch nichts darzustellen — gespeicherte Ressourcen erscheinen hier, sobald sie angelegt werden.
# Nur für einen Build ganz ohne Metrikanbieter. Ein Anbieter, der lediglich zu
# langsam war, bekommt chart-pending-note — beides nie verwechseln (#956).
chart-sample-note = Beispieldaten: dieser Build hat keinen Live-Metrikanbieter, das Diagramm unten ist also ein Platzhalter und keine Messung.
chart-pending-note = Die Live-Zahlen für dieses Zeitfenster werden noch erhoben. Bis sie eintreffen wird nichts dargestellt — es werden keine Platzhalterzahlen gezeigt.
chart-pending-empty = Warten auf die Live-Zahlen…
chart-pending-retry = Jetzt erneut versuchen
# #1078: gemessen, aber aus Schreibzählern im Speicher statt aus einem exakten
# Speicherlesevorgang gezählt. Eine Kennzeichnung, keine Warnung.
chart-approximate-note = Näherungswert: aus den jüngsten Schreibvorgängen gezählt und noch nicht mit dem Speicher abgeglichen.
chart-approximate-history-note = Näherungswert: aus den jüngsten Schreibvorgängen gezählt und noch nicht mit dem Speicher abgeglichen. Eine gestrichelte Linie zeigt nur die Schreibvorgänge seit dem Lesen der Zähler aus dem Speicher; ihr früherer Verlauf wird noch geladen.
chart-legend-history-loading = Verlauf wird geladen
chart-counts-unsupported = Ressourcenzählungen sind für dieses Speicher-Backend nicht verfügbar.
chart-counts-unsupported-note = Dieses Speicher-Backend kann gespeicherte Ressourcen nicht zählen, daher werden weder Summen noch ein Diagramm angezeigt. Das bedeutet nicht, dass der Mandant leer ist.
chart-withheld = Ressourcenzahlen werden ohne verifizierte Anmeldung nicht angezeigt.
chart-withheld-note = Es werden weder Summen noch ein Diagramm angezeigt: Diese Anfrage enthält keine verifizierte Anmeldung, daher kann der Server nicht feststellen, für welchen Mandanten er Zahlen zeigen darf. Das bedeutet nicht, dass der Mandant leer ist.
# #1078: wann die Zahlen auf der Seite gelesen wurden. $time ist eine UTC-Uhrzeit,
# mit vorangestelltem Datum, wenn sie nicht von heute ist (z. B. "14:02:31 UTC").
chart-as-of = Stand: { $time }.
search-index-rebuilding = Suchindex wird neu aufgebaut — { $percent } % ({ $processed } von { $total } Ressourcen). Suchen können gespeicherte Ressourcen übersehen, bis der Aufbau abgeschlossen ist.
search-index-rebuilding-counting = Suchindex wird neu aufgebaut. Suchen können gespeicherte Ressourcen übersehen, bis der Aufbau abgeschlossen ist.
search-index-rebuild-failed = { $errors ->
    [one] Der letzte Neuaufbau des Suchindex hat eine Ressource nicht indiziert. Suchen finden sie erst nach einem erfolgreichen Neuaufbau; GET $reindex-status/{ $job } nennt die betroffene Ressource.
   *[other] Der letzte Neuaufbau des Suchindex hat { $count } Ressourcen nicht indiziert. Suchen finden sie erst nach einem erfolgreichen Neuaufbau; GET $reindex-status/{ $job } nennt die betroffenen Ressourcen.
  }
search-index-rebuild-failed-job = Der letzte Neuaufbau des Suchindex ist vor dem Abschluss fehlgeschlagen. Suchen können gespeicherte Ressourcen übersehen, bis ein Neuaufbau erfolgreich ist; GET $reindex-status/{ $job } nennt den Grund.
chart-table-toggle = Als Tabelle anzeigen
chart-table-when = Zeitpunkt
chart-focus-series = Diese Serie fokussieren
chart-unfocus-series = Alle Serien anzeigen

## Fußzeile

footer-copyright = © { $year } { -org-name }

## Verlauf & Versionen (#236)

history-heading = Verlauf & Versionen
history-lede = Zwei Versionen einer Ressource vergleichen. Der Speicher ist vollständig versioniert; dies liest ihn über die übliche _history- und vread-API.
history-type-label = Ressourcentyp
history-id-label = Ressourcen-ID
history-id-placeholder = Ressourcen-ID
history-load = Laden
history-tabs-label = Verlaufsbereich
history-tab-instance = Instanz
history-tab-type = Typ-Feed
history-tab-system = System-Feed
history-versions-label = Versionen
history-current = aktuell
history-op-create = erstellt
history-op-update = geändert
history-op-patch = gepatcht
history-op-delete = gelöscht
history-op-version = Version
history-from = Von
history-to = Bis
history-show-metadata = Metadatenänderungen anzeigen
history-empty = Laden Sie eine Ressource und wählen Sie zwei Versionen zum Vergleich.
history-load-error = Der Verlauf dieser Ressource konnte nicht geladen werden.
history-not-found = Kein Verlauf für diese Ressource — Typ und ID prüfen.
history-feed-resource = Ressource
history-feed-version = Version
history-feed-interaction = Interaktion
history-feed-when = Zeitpunkt
history-feed-more = Mehr laden
history-feed-empty = Noch keine Verlaufseinträge.
history-feed-error = Der Verlauf konnte nicht geladen werden.
history-diff-heading = { $from }
history-metadata-hidden = { $count ->
    [one] { $count } Metadatenänderung ausgeblendet
   *[other] { $count } Metadatenänderungen ausgeblendet
}
history-textual = Vollständigen Text-Diff anzeigen
history-changes-truncated = Es werden nur die ersten { $count } Feldänderungen angezeigt; diese Versionen unterscheiden sich in weiteren.
history-textual-truncated = Es werden nur die ersten { $count } Zeilen angezeigt; diese Versionen sind für eine vollständige zeilenweise Ansicht zu unterschiedlich.
history-only-metadata = Zwischen diesen Versionen änderten sich nur die Metadaten.
history-identical = Diese beiden Versionen sind identisch.
history-deleted = { $version } ist eine Löschung — es gibt nichts zu vergleichen.
history-parse-error = Diese Versionen konnten nicht als JSON gelesen werden.
## Shared search builder (#234)

queries-run = Ausführen
queries-delete = Löschen

## SearchParameter-Ansicht (#238)

sp-heading = Suchparameter
sp-lede = Durchsuche die Parameter, mit denen dieser Server Suchen auflöst, gefiltert nach Basis-Ressourcentyp. Gespeicherte Parameter lassen sich anlegen, bearbeiten und löschen; die Registry übernimmt Änderungen pro Tenant.
sp-version-label = FHIR-Version
sp-degraded = Die Suchparameter konnten gerade nicht von diesem Server geladen werden — der Selbstaufruf an /SearchParameter schlug fehl (bei aktivierter Authentifizierung fehlt meist das ausgehende Service-Token oder es ist ungültig). Die Seite versucht es bei der nächsten Anfrage erneut.
sp-degraded-unsupported = Suchparameter lassen sich auf diesem Speicher nicht auflisten: der Aufruf von /SearchParameter antwortete 501 Not Implemented, weil das Backend für diesen Typ keine Suche hat.
sp-empty = Auf diesem Server sind für diese FHIR-Version keine Suchparameter gespeichert, daher gibt es nichts aufzulisten.
sp-rail-label = Ressourcenfilter
sp-rail-search = Typen filtern
sp-rail-recent = Zuletzt verwendet
sp-rail-types = Ressourcentypen
sp-rail-all = Alle Typen
sp-facet-type = Typ
sp-facet-type-label = Nach Parametertyp filtern
sp-facet-source = Quelle
sp-facet-source-label = Nach Quelle filtern
sp-source-embedded = eingebettet
sp-source-stored = gespeichert
sp-source-config = Konfiguration
sp-chip-conflict = Konflikt
sp-chip-overrides = überschreibt Spez.
sp-chip-shadowed = verdeckt
sp-col-code = Code
sp-col-type = Typ
sp-col-base = Basis
sp-col-expression = Ausdruck
sp-col-source = Quelle
sp-total = { $count } Parameter
sp-pagination-label = Seiten
sp-page-prev = Zurück
sp-page-next = Weiter
sp-detail-label = Parameterdetails
sp-detail-empty = Kein Parameter ausgewählt
sp-detail-empty-hint = Wähle eine Zeile, um Definition, Ausdruck und die Auflösung im Register zu prüfen.
sp-detail-readonly = Spezifikationsparameter (aus der Datendatei einkompiliert) — schreibgeschützt.
sp-field-url = Kanonische URL
sp-field-name = Name
sp-field-status = Status
sp-field-base = Basis-Ressourcentypen
sp-field-expression = FHIRPath-Ausdruck
sp-field-description = Beschreibung
sp-field-target = Zieltypen
sp-field-components = Komponenten
sp-status-hint = Der Loader stuft den Draft-Status der Spezifikation beim Laden auf active hoch.
sp-note-conflict = Doppeltes (base, code) innerhalb derselben Quelle wie { $url } — das Register lehnt diese Kollision ab (DuplicateCode).
sp-note-overrides = Überschreibt { $url } auf (base, code): eine gespeicherte Definition hat Vorrang vor dem Spezifikationsparameter und löst daher die Suchen auf. Das Register loggt ein WARN mit beiden URLs.
sp-note-shadowed = Verdeckt durch { $url } auf (base, code): eine Quelle mit höherem Vorrang löst die Suchen für diesen Slot auf.
sp-note-empty-expression = Leerer Ausdruck: der Extractor indexiert keine Zeilen, jede Suche über diesen Parameter liefert stillschweigend nichts.
sp-note-no-target = Referenzparameter ohne Zieltypen: verkettete Suche kann den referenzierten Typ nicht auflösen.
sp-note-choice-type = Choice-Typ-Ausdruck: der Extractor schreibt ofType(T) / as T vor der Auswertung gegen das gespeicherte JSON auf das konkrete Element um (z. B. valueQuantity).
sp-new = Neuer Suchparameter
sp-edit = Bearbeiten
sp-delete = Löschen
sp-delete-confirm = Diesen gespeicherten Suchparameter löschen? Suchen, die ihn verwenden, finden nach der Aktualisierung der Registry keine Treffer mehr.
cmp-new = Neue Compartment-Definition
cmp-edit = Bearbeiten
cmp-delete = Löschen
cmp-delete-confirm = Diese Compartment-Definition löschen? Ihre Compartment-Routen funktionieren dann nicht mehr.
crud-delete-failed = Das Element konnte nicht gelöscht werden.

## Compartment-Ansicht & Tester (#237)

cmp-heading = Compartments
cmp-lede = Die Compartment-Definitionen, mit denen dieser Server /{"{"}compartment{"}"}/{"{"}id{"}"}/{"{"}type{"}"}-Anfragen routet, und ein Tester, der beantwortet: Ist dieser Typ in diesem Compartment, über welche Parameter, und welche Suche führt der Server aus?
cmp-rail-label = Compartment-Definitionen
cmp-rail-heading = Compartments
cmp-degraded = Die Compartment-Definitionen konnten gerade nicht von diesem Server geladen werden — der Selbstaufruf an /CompartmentDefinition schlug fehl (bei aktivierter Authentifizierung fehlt meist das ausgehende Service-Token oder es ist ungültig). Die Seite versucht es bei der nächsten Anfrage erneut.
cmp-degraded-unsupported = Compartment-Definitionen lassen sich auf diesem Speicher nicht auflisten: der Aufruf von /CompartmentDefinition antwortete 501 Not Implemented, weil das Backend für diesen Typ keine Suche hat.
cmp-empty = Auf diesem Server sind für diese FHIR-Version keine Compartment-Definitionen gespeichert, daher gibt es nichts aufzulisten.
cmp-rail-note = Die Definitionen sind gespeicherte Ressourcen, beim Start aus der FHIR-Spezifikation angelegt. Bearbeiten und Löschen wirken hier pro Tenant.
cmp-tabs-label = Compartment-Bereiche
cmp-tab-definition = Definition
cmp-tab-members = Mitglieder
cmp-tab-tester = Tester
cmp-field-code = Code
cmp-field-status = Status
cmp-field-url = Kanonische URL
cmp-field-version = Version
cmp-field-publisher = Herausgeber
cmp-field-description = Beschreibung
cmp-field-search = search
cmp-field-experimental = experimental
cmp-search-why = Aus würde bedeuten, dass keine Compartment-Route für dieses Compartment auflöst.
cmp-on = an
cmp-off = aus
cmp-yes = ja
cmp-no = nein
cmp-readonly-note = Schreibgeschützt: diese Werte stammen aus den in den Server einkompilierten Spezifikationsdefinitionen.
cmp-filter-members = Mitglieder
cmp-filter-all = Alle Typen
cmp-filter-excluded = Ausgeschlossen
cmp-member = Mitglied
cmp-excluded = ausgeschlossen
cmp-tester-id = Id
cmp-tester-target = Zieltyp (oder *)
cmp-tester-run = Testen
cmp-result-member = ✓ Mitglied — über { $params }
cmp-result-flat = // äquivalente flache Suche
cmp-result-member-note = Der Server löst die Compartment-Route zu dieser Suche über die Referenzparameter des Typs auf.
cmp-result-self = ✓ Mitglied — die Compartment-Ressource selbst ({"{"}def{"}"})
cmp-result-self-note = Die Compartment-Instanz ist trivialerweise in ihrem eigenen Compartment; die Route liest die Ressource direkt.
cmp-result-notmember = ✕ { $type } ist kein Mitglied dieses Compartments
cmp-result-notmember-note = Der Server antwortet mit 404 und einem OperationOutcome für Typen, die keine Compartment-Mitglieder sind.
cmp-result-fanout = Fächert auf { $count } Mitgliedstypen auf
cmp-result-fanout-note = Ausgeschlossene Typen werden übersprungen, nicht fehlgeschlagen — der Fan-out lässt Nicht-Mitgliedstypen weg statt zu scheitern.
queries-builder-heading = Such-Builder
queries-url-label = FHIR-Such-URL
queries-url-placeholder = GET /Patient?name=smith&birthdate=ge1980-01-01
queries-recent = Zuletzt
queries-recent-heading = Letzte Suchen
queries-recent-empty = Noch keine letzten Suchen — führe eine aus, um sie hier einzutragen.
queries-invalid-url = Gib eine Suche wie GET /Patient?name=smith ein — der Ressourcentyp kommt aus dem Pfad.
queries-invalid-fhir-escape = Diese Abfrage enthält eine ungültige FHIR-Escapesequenz. Korrigiere den maskierten Wert, bevor du ihn visuell bearbeitest.

queries-conditions = Bedingungen
queries-add-condition = Bedingung hinzufügen
queries-includes = Includes
queries-result-controls = Ergebnis-Steuerung
queries-remove = Entfernen
queries-match-is = ist
queries-or = + oder
plain-pill = In einfachen Worten
plain-find = Finde {"{type}"}-Einträge
plain-read = {"{type}"} {"{id}"} öffnen
plain-clause = {"{path}"} {"{verb}"} {"{value}"}
plain-clause-no-value = {"{path}"} {"{verb}"}
plain-and = und
plain-or = oder
plain-arrow = {" "}→
plain-has = die ein verknüpftes {"{type}"} haben, dessen {"{param}"} {"{verb}"} {"{value}"}
plain-has-no-value = die ein verknüpftes {"{type}"} haben, dessen {"{param}"} {"{verb}"}
plain-include = Zusätzlich wird der {"{param}"} jedes {"{type}"} zurückgegeben{"{target}"}
plain-revinclude = Plus jedes {"{type}"}, dessen {"{param}"} hierher zeigt
plain-iterate = (wiederholt)
plain-count = Zeigt {"{n}"} pro Seite
plain-unknown-param = "{"{param}"}" ist kein Suchparameter für {"{type}"}
plain-sort = Sortiert nach {"{sort}"}
plain-verb-is = ist
plain-verb-contains = enthält
plain-verb-exact = ist genau
plain-verb-missing = ist vorhanden/fehlt
plain-verb-missing-true = fehlt
plain-verb-missing-false = ist vorhanden
plain-verb-not = ist nicht
plain-verb-text = entspricht dem Text
plain-verb-in = ist im Value Set
plain-verb-not-in = ist nicht im Value Set
plain-verb-identifier = hat den Identifier
plain-verb-of-type = hat einen Identifier vom Typ
plain-verb-ge = ist am oder nach
plain-verb-le = ist am oder vor
plain-verb-gt = ist nach
plain-verb-lt = ist vor
plain-verb-ne = ist nicht
plain-verb-eq = ist
plain-verb-sa = beginnt nach
plain-verb-eb = endet vor
plain-verb-ap = ist ungefähr
queries-related-heading = Verwandte Daten einbeziehen
queries-related-sub = Fügt verbundene Ressourcen zu den Ergebnissen hinzu.
queries-related-add-include = Eine referenzierte Ressource einbeziehen
queries-related-add-revinclude = Hierher verweisende Ressourcen einbeziehen
queries-iterate = Iterieren
queries-sort-label = Sortierung
queries-sort-default = Standard
queries-sort-recent = Neueste zuerst
queries-sort-oldest = Älteste zuerst
queries-sort-id = ID
queries-modify-heading = Modifikatoren
queries-mod-exact = ganzer Wert inkl. Groß-/Kleinschreibung & Akzente
queries-mod-contains = Treffer irgendwo im Text
queries-mod-missing = Feld ist vorhanden / fehlt
queries-mod-text = erweiterte Textbehandlung
queries-mod-not = keiner der Werte trifft zu
queries-mod-above = dieser oder ein Vorfahr
queries-mod-below = dieser oder ein Nachfahre
queries-mod-in = Mitglied des Value Sets
queries-mod-not-in = kein Mitglied des Value Sets
queries-mod-identifier = Referenz nach Identifier abgleichen
queries-mod-of-type = Identifier-Typ, -System und -Wert abgleichen
queries-chain-into = Nach einer Eigenschaft der referenzierten Ressource filtern
queries-chain-any-target = beliebig
queries-has-pill = hat eine verknüpfte
queries-has-type-placeholder = Ressourcentyp
queries-has-via = verknüpft über
queries-has-where = wobei ihr
queries-add-has = ⧉ Eine hierher verweisende Ressource filtern
queries-param-placeholder = Parameter
queries-param-none = Keine passenden Parameter
queries-param-unknown = Kein Suchparameter für {"{type}"}. Wähle einen aus der Liste.
queries-value-placeholder = Wert
queries-results = Ergebnisse
queries-results-total = { $count } Ergebnisse
queries-results-total-partial = { $count }+ Ergebnisse
queries-results-included = { $count } eingeschlossen
queries-results-empty = Keine Ergebnisse.
queries-searching = Suche läuft…
queries-search-elapsed = { $seconds } Sekunden vergangen
queries-search-cancel = Abbrechen
queries-search-slow = Diese Suche dauert länger als erwartet. Sie können weiter warten oder sie abbrechen.
queries-search-keep-waiting = Weiter warten
queries-results-previous = Vorherige Ergebnisse
queries-col-updated = Aktualisiert
queries-copy-id = ID kopieren
queries-copied = Kopiert
queries-prev = Zurück
queries-next = Weiter
queries-results-fetch-error = Ergebnisse von { $origin } konnten nicht geladen werden. Prüfen Sie HFS_BASE_URL und versuchen Sie es erneut.

queries-rail-heading = Ressourcentypen
queries-rail-filter = Typen filtern

## Suche — natürliche Sprache & visueller Builder (#255)

search-heading = Suche
search-lede = Beschreiben Sie, wonach Sie suchen, oder bauen Sie die Abfrage selbst. So oder so erhalten Sie eine FHIR-Suchabfrage, die Sie lesen, korrigieren und ausführen können.
search-query-tag = ABFRAGE
search-copy = Abfrage kopieren

search-mode-label = Wie die Abfrage entsteht
search-mode-nl = Natürliche Sprache
search-mode-builder = Visueller Builder

search-nl-label = Suche beschreiben
search-nl-placeholder = Beschreiben Sie, wonach Sie suchen — z. B. Patienten namens Smith, geboren nach 1980
search-nl-hint = Ihr Text und die Suchparameter dieses Servers gehen an das Sprachmodell. Patientendaten niemals. Die erzeugte Abfrage wird unten angezeigt — zum Prüfen und Ausführen.
search-nl-working = Wird übersetzt…
search-nl-caveats = Wichtig zu wissen:
search-nl-unsupported = Das ist keine Suche, die dieser Server ausführen kann. Beschreiben Sie die Datensätze, die Sie finden möchten.

search-nl-example-1 = Weibliche Patientinnen über 65 mit Diabetes-Diagnose
search-nl-example-2 = Beobachtungen der letzten 30 Tage, neueste zuerst
search-nl-example-3 = Laufende Fälle im Boston General

search-setup-heading = Suche in natürlicher Sprache ist verfügbar
search-setup-body = Verwandelt Beschreibungen in Alltagssprache in FHIR-Suchabfragen. Dafür wird ein API-Schlüssel für ein Sprachmodell benötigt — der Server liest ihn aus der Umgebung, und er gelangt nie auf diese Seite. Bis einer gesetzt ist, nutzen Sie den visuellen Builder unten.
search-setup-key-placeholder = Ihr API-Schlüssel
search-setup-disable = Um die Funktion vollständig zu entfernen — Endpunkt, Seite und diesen Hinweis — setzen Sie HFS_NL_SEARCH_ENABLED=false.
search-setup-docs = Anleitung lesen

## Ressourcen-Editor (#264)

editor-heading = Ressourcen-Editor
editor-lede = Bearbeiten Sie eine Ressource anhand ihres Schemas: fügen Sie jedes vom Schema erlaubte Element in beliebiger Tiefe hinzu — auch Extensions, an jedem Knoten, der sie zulässt.
editor-title = Ressource bearbeiten
editor-view-label = Bearbeitungsmodus
editor-view-form = Geführtes Formular
editor-view-json = JSON
editor-save = Änderungen speichern
editor-delete = Löschen
editor-remove = Diesen Knoten entfernen
editor-saved = Gespeichert.
# Header notice while creating a document that carries an id (#1751).
editor-save-target = Wird gespeichert als { $target }
editor-id-exists = { $target } existiert bereits. Beim Speichern wird eine neue Version hinzugefügt.
editor-id-exists-confirm = Neue Version speichern
# Shared unsaved-changes tracker (#1240): the pill next to a Save button and
# the confirm shown for in-page closes (a modal, an addbox disclosure).
unsaved-changes = Ungespeicherte Änderungen
unsaved-discard-confirm = Es gibt ungespeicherte Änderungen. Verwerfen und schließen?
unsaved-leave-confirm = Es gibt ungespeicherte Änderungen. Verwerfen und diese Seite verlassen?
unsaved-leave-action = Verwerfen und verlassen
# The shared in-page confirmation's confirm button (#1667); its cancel
# button reuses action-cancel.
confirm-dialog-ok = Bestätigen
editor-load-error = Diese Ressource konnte nicht geladen werden.
editor-confirm-delete = Diese Ressource löschen? Das lässt sich nicht rückgängig machen.
editor-invalid-json = Das ist kein gültiges JSON und kann daher nicht als Formular bearbeitet werden. Ihr Text bleibt unverändert.
editor-source-hint = Bearbeite hier oder im geführten Formular: beide zeigen immer dasselbe Dokument.
editor-format = Formatieren
editor-format-title = Dokument formatieren (Shift+Alt+F)
editor-format-invalid = Behebe zuerst die JSON-Syntaxfehler, bevor du formatierst.

editor-add = Element hinzufügen
editor-add-close = Schließen
editor-add-added = hinzugefügt
editor-add-undo = Rückgängig
editor-collection-add = Hinzufügen
editor-add-undo-pending = Rückgängig ist während der Aktualisierung des Formulars nicht verfügbar.
editor-add-undo-unavailable = Rückgängig ist nach einer Änderung des Dokuments nicht mehr verfügbar.
editor-update-failed = Das Formular konnte nicht aktualisiert werden. Versuchen Sie das geänderte Feld erneut, bevor Sie ein Element hinzufügen oder entfernen.
editor-add-elements = Elemente
editor-add-extensions = Extensions
editor-must-support-badge = MS
editor-binding-hint = An ein Value Set gebunden — Codes stammen daraus; Stärke angezeigt
editor-legend-live = Beim Tippen geprüft: Struktur, Kardinalität, erforderliche Bindings
editor-legend-save = Beim Speichern geprüft: Constraints und Terminologie
vd-form-legend-live = Beim Tippen geprüft: Struktur, Kardinalität, erforderliche Bindings sowie FHIRPath-Syntax / SQL-on-FHIR-Regeln
vd-form-invalid-chip = Ungültiges JSON
lib-form-legend-live = Beim Tippen geprüft: Struktur, Kardinalität, erforderliche Bindings
lib-form-legend-save = Beim Speichern geprüft: SQL-on-FHIR-Library-Typ und das SQL-Attachment
lib-form-legend-content = Das SQL-Attachment (content) wird hier nicht aufgeführt: es wird in der SQL-Karte unten bearbeitet
editor-deferred-badge = beim Speichern
editor-deferred-hint = Codes werden beim Speichern gegen das Value Set geprüft (und live im Picker, wenn ein Terminologieserver konfiguriert ist)
editor-must-support-hint = Must-support: Konsumenten dieses Profils müssen dieses Element verarbeiten können
editor-add-filter = Elemente und Extensions filtern
editor-add-another = weiteres hinzufügen
editor-pick-type = Typ wählen…
editor-extension-url = Extension-URL
editor-add-extension = Extension hinzufügen

editor-valid = Keine Probleme.
editor-issues = { $count ->
    [one] { $count } Problem
   *[other] { $count } Probleme
}

editor-modifier-badge = Modifier
editor-modifier-warning = Eine Modifier-Extension ändert die Bedeutung der Ressource. Ein System, das sie nicht kennt, muss die Verarbeitung verweigern.
editor-unknown-badge = nicht im Schema
editor-unknown-hint = Das Schema beschreibt dieses Element nicht. Es wird angezeigt, damit es nicht stillschweigend verloren geht, und beim Speichern erhalten.

editor-primitive-extension-badge = + Extension
editor-primitive-extension-hint = Dieser Wert trägt eigene Extensions (ein `_`-Geschwister im JSON). Sie bleiben beim Speichern erhalten.

editor-collapse-all = Alle einklappen
editor-expand-all = Alle ausklappen
json-view-toggle-fold = JSON-Abschnitt umschalten
editor-versions = Versionen
editor-versions-none = Keine früheren Versionen.
## Verlauf & Versionen (#236)

## Ressourcen-Arbeitsbereich (#282)

resources-heading = Ressourcen
resources-lede = FHIR-Ressourcen durchsuchen, suchen, erstellen und bearbeiten. In natürlicher Sprache suchen oder die Abfrage selbst bauen, dann ein Ergebnis zum Bearbeiten öffnen.
resources-create = Ressource erstellen
resources-create-typed = { $type } erstellen
resources-create-invalid-type = Dieser Ressourcentyp ist in der ausgewählten FHIR-Version nicht verfügbar. Korrigieren Sie die Abfrage oder wählen Sie einen Typ aus der Liste.
resources-create-not-advertised = Dieser Server erlaubt das Erstellen dieses Ressourcentyps nicht. Sie können ihn weiterhin durchsuchen.
resources-create-schema-unavailable = Für diesen Ressourcentyp gibt es in der ausgewählten FHIR-Version kein Editorschema. Die UI kann ihn deshalb nicht sicher erstellen.
resources-create-metadata-unavailable = Die Serverfähigkeiten sind nicht verfügbar. Das Erstellen bleibt deaktiviert, bis die UI sie prüfen kann.
resources-save-blocked = Beheben Sie die Validierungsprobleme vor dem Speichern.
resources-save-invalid = Das JSON ist ungültig — beheben Sie es vor dem Speichern.
resources-edit-title = Ressource bearbeiten
resources-tab-edit = Bearbeiten
resources-tab-history = Verlauf
resources-types-heading = Ressourcentypen
rail-all-types-heading = Alle Typen
rail-count-approximate = Näherungswert: aus den jüngsten Schreibvorgängen gezählt und noch nicht mit dem Speicher abgeglichen.

queries-saved-group = Gespeichert

nav-collapse = Menü einklappen

batch-heading = Batch / Transaction
batch-lede = Lade ein FHIR-Bundle hoch, prüfe die auszuführenden Aktionen, führe es gegen diesen Server aus und lies das Ergebnis jedes Eintrags.
batch-upload = Hochladen
batch-drop-hint = Bundle-JSON-Datei hier ablegen
batch-drop-browse = oder klicken zum Durchsuchen
batch-invalid-json = Diese Datei ist kein gültiges JSON.
batch-not-a-bundle = Dieses JSON ist kein FHIR-Bundle.
batch-bad-type = Hier lassen sich nur Bundles vom Typ batch oder transaction ausführen.
batch-request = Anfrage
batch-entries = Einträge
batch-semantics-batch = Batch: Einträge laufen unabhängig — ein fehlgeschlagener Eintrag stoppt die anderen nicht und macht sie nicht rückgängig.
batch-semantics-transaction = Transaction: alles oder nichts — schlägt ein Eintrag fehl, rollt der Server das gesamte Bundle zurück.
batch-tab-actions = Aktionen
batch-tab-json = Bundle-JSON
batch-no-body = (kein Body — dieser Eintrag adressiert nur eine Ressource)
batch-cancel = Abbrechen
batch-execute = Ausführen
batch-plan-heading = Ausführungsplan
batch-done = Fertig
batch-response-heading = Ergebnisse pro Aktion
batch-sum-created = erstellt
batch-sum-updated = aktualisiert
batch-sum-other = gelesen/sonstige
batch-sum-failed = fehlgeschlagen
batch-request-failed = Die Anfrage ist fehlgeschlagen.
batch-reading = Bundle wird gelesen…
batch-executing = Wird ausgeführt…
batch-read-failed = Die Datei konnte nicht gelesen werden.

## Bulk Import workspace (#527)

bulk-import-title = Massenimport
bulk-import-lede = Vorkoordinierte FHIR-Datensätze mit der Bulk-Data-Operation $bulk-submit an einen Data Recipient senden.
bulk-import-detail-lede = Manifeste, Status und Ausführungsprotokoll dieser Übermittlung.
bulk-import-new = Neue Submission
bulk-import-create-title = Bulk Submission anlegen
bulk-import-field-name = Name der Submission
bulk-import-auth = Authentifizierung
bulk-import-auth-none = Keine
bulk-import-auth-none-hint = Es wird kein Authorization-Header gesendet.
bulk-import-auth-backend = Backend-Services-Authentifizierung
bulk-import-auth-backend-hint = Holt ein Zugriffstoken und sendet es als Bearer im Authorization-Header.
bulk-import-field-client-id = Client-ID
bulk-import-field-client-id-hint = Registrieren Sie diesen Datenanbieter beim Empfänger und erhalten Sie eine Client-ID.
bulk-import-field-token-url = Token-URL
bulk-import-field-token-url-hint = Token-Endpunkt-URL des Autorisierungsservers.
bulk-import-jwks-hint = Registrieren Sie den öffentlichen Schlüssel dieses Servers beim Empfänger über die JWKS-URL:
bulk-import-test-auth = Authentifizierung testen
bulk-import-test-auth-ok = Authentifizierung erfolgreich.
bulk-import-create-submit = Senden
bulk-import-advanced = Erweiterte Optionen
bulk-import-unavailable = Das Storage-Backend hostet keinen Settings-Store; Submissions können nicht gespeichert werden.
bulk-import-save-failed = Die Submission konnte nicht gespeichert werden. Das Server-Log enthält die Details.
bulk-import-submissions = Submissions
bulk-import-records = Einträge
bulk-import-col-name = Name
bulk-import-col-status = Status
bulk-import-col-created = Erstellt
bulk-import-col-destination = Ziel
bulk-import-empty = Noch keine Submissions. Legen Sie eine an, um zu beginnen.
bulk-import-all = Alle Submissions
bulk-import-status-not-started = Nicht gestartet
bulk-import-status-in-progress = In Bearbeitung
bulk-import-status-stopped = Angehalten
bulk-import-status-completed = Abgeschlossen
bulk-import-status-failed = Fehlgeschlagen
bulk-import-status-error = Die letzte Statusänderung hat den Datenempfänger nicht erreicht, diese Submission ist daher unverändert – bitte erneut versuchen. ({ $detail })
bulk-import-status-pending = Die letzte Statusänderung hat den Datenempfänger nicht erreicht; sie bleibt vorgemerkt und wird automatisch erneut gesendet, solange diese Seite geöffnet ist. ({ $detail })
bulk-import-detail-recipient = Datenempfänger
bulk-import-detail-id = Submission-ID
bulk-import-detail-submitter = Einreicher
bulk-import-detail-created = Erstellt
bulk-import-detail-status = Status
bulk-import-detail-auth = Authentifizierung
bulk-import-abort = Abbrechen
bulk-import-mark-completed = Als abgeschlossen markieren
bulk-import-delete = Löschen
bulk-import-edit = Bearbeiten
bulk-import-edit-title = Submission bearbeiten
bulk-import-edit-submit = Änderungen speichern
bulk-import-field-manifest-url = Manifest-URL
bulk-import-field-manifest-url-hint = URL eines Bulk-Export-Manifests mit einem vorkoordinierten FHIR-Datensatz.
bulk-import-field-output-format = Format
bulk-import-field-output-format-hint = Das Format der Bulk-Data-Dateien im Manifest.
bulk-import-field-headers = Header für Dateiabrufe
bulk-import-field-headers-hint = HTTP-Header, die der Empfänger beim Abruf einer Datendatei verwenden soll, je Zeile "Name: Wert".
bulk-import-log = Submission-Protokoll
bulk-import-log-empty = Noch nichts übermittelt.
bulk-import-field-submitter-system = Einreicher-System
bulk-import-field-submitter-value = Einreicher-Wert
bulk-import-field-submitter-hint = Muss einem beim Empfänger registrierten Identifier entsprechen (außerhalb des Protokolls abgestimmt). Leer lassen für die generierten Standardwerte.
bulk-import-processing = Verarbeitung
bulk-import-processing-waiting = Warten auf den ersten Statusbericht des Empfängers …
bulk-import-result = Ergebnis
bulk-import-result-finished = Verarbeitung abgeschlossen um
bulk-import-result-outputs = Ausgabedateien
bulk-import-result-errors = Fehlerdateien
bulk-import-result-warnings = Warnungen
bulk-import-result-warnings-note = { $count ->
    [one] { $count } Ressource mit Warnungen markiert (z. B. wird für die Suche neu indexiert)
   *[other] { $count } Ressourcen mit Warnungen markiert (z. B. werden für die Suche neu indexiert)
}
ui-cancel = Abbrechen
ui-close = Schließen
ui-combobox-selected-label = Ausgewählte Einträge
ui-combobox-remove = Entfernen
ui-combobox-added = Hinzugefügt
ui-combobox-removed = Entfernt
ui-combobox-loading = Vorschläge werden geladen …
ui-combobox-results-updated = Verfügbare Vorschläge:
ui-combobox-error = Vorschläge konnten nicht geladen werden. Versuchen Sie es erneut.
ui-combobox-name-now = jetzt { $name }
ui-combobox-footer-total = { $count } Treffer · scrollen für mehr
ui-combobox-footer-more = Weitere Treffer · scrollen für mehr
ui-combobox-footer-end = Ende der Ergebnisse
ui-combobox-loading-more = Weitere Treffer werden geladen…
editor-orphans-title = Diese Probleme haben noch kein Feld — fügen Sie die Elemente hinzu, um sie zu beheben
editor-too-large = Dieses Dokument ist zu groß für das geführte Formular. Bearbeiten Sie es in der JSON-Ansicht: Es wird weiterhin bei der Eingabe geprüft und kann gespeichert werden.
editor-too-large-issues = Die ersten Probleme in diesem Dokument
editor-hint-date = FHIR date: YYYY, YYYY-MM oder YYYY-MM-DD
editor-hint-datetime = FHIR dateTime: YYYY, YYYY-MM, YYYY-MM-DD oder ein vollständiger Zeitstempel mit Zeitzone (2024-05-17T14:30:00+02:00)
editor-hint-time = FHIR time: HH:MM:SS
editor-hint-instant = FHIR instant: vollständiger Zeitstempel mit Zeitzone, z. B. 2024-05-17T14:30:00.000Z

## Abonnement-Seite (#580)

subs-title = Abonnements
subs-lede = Schreibgeschützte Sicht auf die Abonnement-Engine: jedes registrierte Abonnement, sein Kanal, Live-Status und Zustellzähler.
subs-unavailable = Die Abonnement-Engine ist auf diesem Server nicht aktiviert.
subs-unavailable-how = Zum Aktivieren HFS starten mit:
subs-empty = Für diesen Mandanten sind keine Abonnements registriert.
subs-card-failing = Fehlgeschlagen
subs-card-failing-sub = Braucht Aufmerksamkeit
subs-card-idle = Inaktiv
subs-card-idle-sub = Keine Clients
subs-card-active = Aktiv
subs-card-active-sub = wird zugestellt
subs-card-delivered = Zugestellt in 24 h
subs-card-delivered-sub = { $rate }% beim ersten Versuch
subs-card-delivered-none = keine Zustellungen im Fenster
subs-table-heading = Abonnements
subs-sort = Sortieren
subs-sort-status = Status
subs-sort-sent = Meistgesendet
subs-sort-fails = Fehlerserie
subs-col-subscription = Abonnement
subs-col-channel = Kanal
subs-col-status = Status
subs-col-last24 = Letzte 24 h
subs-col-sent = Gesendet
subs-col-fails = Fehlerserie
subs-state-active = Aktiv
subs-state-error = Fehler
subs-state-idle = 0 Clients
subs-state-requested = Angefragt
subs-state-off = Aus

## Bulk Export workspace (#537)

bulk-export-title = Massenexport
bulk-export-lede = Daten mit der FHIR-Bulk-Data-Operation $export als NDJSON-Dateien aus diesem Server exportieren.
bulk-export-active-title = Exporte
bulk-export-new = Neuer Export
bulk-export-unavailable = Das Storage-Backend hostet keinen Settings-Store; Exportaufträge können nicht verfolgt werden.
bulk-export-scope = Was möchten Sie exportieren?
bulk-export-scope-system = Alles
bulk-export-scope-system-hint = Der gesamte Server — jeder unten ausgewählte Ressourcentyp.
bulk-export-scope-patient = Patienten
bulk-export-scope-patient-hint = Alle Patienten oder nur die ausgewählten, mit den zugehörigen Datensätzen. Nichts Patientenfremdes.
bulk-export-scope-group = Gruppe
bulk-export-scope-group-hint = Nur die Mitglieder einer bereits definierten Kohorte.
bulk-export-field-group-id = Gruppen-ID
bulk-export-field-group-id-hint = Erforderlich für den Gruppen-Umfang: die ID der zu exportierenden FHIR-Group.
bulk-export-field-patients = Patienten
bulk-export-field-patients-placeholder = Patienten suchen
bulk-export-field-patients-hint = Suchen Sie nach Vorname, Nachname oder exaktem Identifier. Leer lassen, um alle Patienten zu exportieren.
bulk-export-field-patients-fallback-placeholder = FHIR-IDs der Patienten
bulk-export-field-patients-fallback-hint = Geben Sie exakte logische FHIR-IDs durch Kommas oder Zeilenumbrüche getrennt ein. Leer lassen, um alle Patienten zu exportieren.
bulk-export-field-patients-id-only-hint = Suchen Sie nach einer exakten FHIR-ID. Leer lassen, um alle Patienten zu exportieren.
bulk-export-patient-options-empty = Keine passenden Patienten gefunden.
bulk-export-patient-invalid = Geben Sie nur gültige logische Patient-IDs ein, getrennt durch Kommas oder Zeilenumbrüche.
bulk-export-field-name = Name
bulk-export-field-name-placeholder = Diabetes-Register 2024
bulk-export-name-required = Geben Sie einen Namen für diesen Export ein.
bulk-export-types = Ressourcentypen
bulk-export-all-resources = Alle Ressourcen
bulk-export-narrow = Eingrenzen
bulk-export-field-elements = FHIR-Elemente
bulk-export-field-type-filter = Typfilter
bulk-export-field-since = Seit
bulk-export-since-all = Gesamter Zeitraum
bulk-export-since-day = Letzter Tag
bulk-export-since-week = Letzte 7 Tage
bulk-export-since-month = Letzte 4 Wochen
bulk-export-since-custom = Benutzerdefiniert
bulk-export-field-since-custom = Benutzerdefinierter Zeitpunkt
bulk-export-since-invalid = Geben Sie einen gültigen FHIR-Zeitpunkt ein, zum Beispiel 2026-08-01T00:00:00Z.
bulk-export-field-until = Bis
bulk-export-field-until-hint = Optionale Obergrenze. RFC 3339, z. B. 2026-08-01T00:00:00Z.
bulk-export-until-before-since = „Bis“ darf nicht vor „Seit“ liegen.
bulk-export-window-since = Seit
bulk-export-window-until = Bis
bulk-export-start = Export starten
bulk-export-clear = Leeren
bulk-export-files-count = { $count ->
    [one] { $count } Datei
   *[other] { $count } Dateien
}
bulk-export-summary-count = { $count ->
    [one] { $count } Export
   *[other] { $count } Exporte
} · { $running } laufend
bulk-export-none = Noch keine Exporte. Wählen Sie „Neuer Export“, um einen zu starten.
bulk-export-status-in-progress = Läuft
bulk-export-status-complete = Abgeschlossen
bulk-export-status-failed = Fehlgeschlagen
bulk-export-status-cancelled = Abgebrochen
bulk-export-progress = Fortschritt
bulk-export-progress-waiting = Warten auf den ersten Statusbericht …
bulk-export-writing = Schreibt { $name }
bulk-export-types-progress = { $done } von { $total } Typen
bulk-export-files = Dateien
bulk-export-finished-in = fertig in
bulk-export-error = Fehler
bulk-export-cancel = Abbrechen
bulk-export-cancel-refused = Der Server hat den Abbruch abgelehnt:
bulk-export-retry = Erneut versuchen
bulk-export-run-again = Erneut ausführen
bulk-export-download-all = Alle Ressourcen herunterladen
bulk-export-download-all-aria = Alle Ressourcen aus { $name } herunterladen
bulk-export-view-files = Dateien anzeigen
bulk-export-more-actions = Weitere Aktionen
bulk-export-delete = Löschen
bulk-export-delete-aria = Export { $name } löschen
bulk-export-delete-warning = { $name } und die zugehörigen Ausgabedateien vom Server löschen? Dies kann nicht rückgängig gemacht werden.
bulk-export-delete-confirm = Export löschen
bulk-export-delete-cancel = Export behalten
bulk-export-delete-error = Der Export konnte nicht sicher gelöscht werden. Die Karte wurde für einen erneuten Versuch beibehalten.
bulk-export-detail-job-heading = Auftrag
bulk-export-detail-field-scope = Umfang
bulk-export-detail-field-started = Gestartet
bulk-export-detail-field-duration = Dauer
bulk-export-detail-outputs-heading = Ausgabedateien
bulk-export-detail-col-type = Ressourcentyp
bulk-export-detail-col-files = Dateien
bulk-export-detail-outputs-empty = Der Export hat keine Ausgabedateien erzeugt.

# CapabilityStatement-Seite (#653)
cap-title = Capability Statement
cap-lede = Was dieser Server aktuell leistet, für den gewählten Tenant und die FHIR-Version — live aus /metadata zusammengesetzt.
cap-summary-heading = Server-Übersicht
cap-summary-description = Beschreibung
cap-summary-url = Basis-URL
cap-summary-fhir-version = FHIR-Version
cap-summary-status = Status
cap-summary-kind = Art
cap-summary-date = Datum
cap-summary-formats = Formate
cap-interactions-heading = System-Interaktionen
cap-transaction-note = transaction wird angeboten, weil das aktive Backend atomare Transaktionen unterstützt; batch ist immer verfügbar.
cap-role-matrix = Backend-Rollenmatrix anzeigen.
cap-operations-heading = Operationen
cap-col-operation = Operation
cap-col-definition = Definition
cap-resources-heading = Fähigkeiten pro Ressource
cap-filter-placeholder = Typen filtern…
cap-col-type = Typ
cap-col-interactions = Interaktionen
cap-col-search-params = Suchparameter
cap-col-includes = Includes
cap-col-revincludes = Revincludes
cap-resources-empty = Kein Ressourcentyp entspricht dem Filter.
cap-raw-toggle = Rohes CapabilityStatement (JSON)
cap-raw-load = Unformatiertes JSON öffnen
cap-raw-loading = Hervorgehobenes JSON wird geladen…
cap-raw-plain = Fallback als unformatiertes JSON. Mit JavaScript wird die Hervorhebung schrittweise geladen.
cap-json-load-error = Dieser JSON-Abschnitt konnte nicht geladen werden. Zum Wiederholen schließen und erneut öffnen.
cap-json-truncated = Anzeige gekürzt
cap-json-path-too-deep = maximale Aufklapptiefe erreicht
cap-json-pagination-label = JSON-Elemente
cap-json-page-prev = Zurück
cap-json-page-next = Weiter
cap-json-collapse-all = Alle einklappen
cap-json-expand-all = Alle ausklappen
cap-json-expanding = Sichtbares JSON wird ausgeklappt…
cap-json-expand-complete = Das gesamte JSON ist ausgeklappt.
cap-json-expand-partial = Die aktuellen Seiten wurden bis zum sicheren Limit ausgeklappt. Die übrigen Knoten bleiben eingeklappt.
cap-json-limit-reached = Das Anzeigelimit für JSON wurde erreicht. Klappen Sie einen anderen Zweig ein, bevor Sie weitere Daten laden.
cap-json-expand-error = Der JSON-Baum konnte nicht ausgeklappt werden. Die aktuelle Ansicht wurde beibehalten; versuchen Sie es erneut.
cap-unavailable = Das CapabilityStatement konnte nicht vom Server geladen werden — der Selbstaufruf benötigt bei aktivierter Authentifizierung eventuell ein Ausgangs-Token.

## Generische JSON-Fold-Labels (#898) — verwendet von Raw-Response-Folds in HTS-UI.
## Die cap-*-Keys oben bleiben spezifisch für CapabilityStatement.
json-fold-loading = JSON wird geladen…
json-fold-load-error = Dieser JSON-Abschnitt konnte nicht geladen werden. Zuklappen und erneut öffnen, um es zu wiederholen.
json-fold-open-plain = Rohes JSON öffnen
json-fold-plain = Roh-JSON-Fallback. Hervorhebung wird inkrementell geladen, wenn JavaScript verfügbar ist.

## Stubs der SQL-on-FHIR-Sektion (#649)


sql-vd-title = View-Definitionen
sql-vd-lede = Erstelle und verwalte die ViewDefinitions, mit denen SQL on FHIR Ressourcen abflacht.

sql-queries-title = SQL-Abfragen
sql-queries-lede = Ad-hoc-SQL über die flachen Tabellen, die deine View-Definitionen erzeugen. Die Ergebnisse aktualisieren sich während der Eingabe.

sql-views-title = SQL-Views
sql-views-lede = Benannte Views, aus denen andere Abfragen und Exporte auswählen. Definiere das SQL einmal; die erzeugten Spalten werden zu einer Tabelle, die alle nutzen können.

sql-export-title = SQL-Export
sql-export-lede = Führt gespeicherte ViewDefinitions, SQL-Abfragen und SQL-Views als langlaufenden $sql-export-Auftrag aus und lädt die Ausgabedateien herunter.
sql-export-active-title = SQL-Exporte

## View-Definitionen-Arbeitsbereich (#649)

vd-new = Neu erstellen
vd-new-title = Neue View-Definition
vd-rail-label = View-Definitionen
vd-rail-heading = View-Definitionen
vd-rail-all-heading = Alle View-Definitionen
vd-filter = Views filtern
vd-none = Noch keine View-Definitionen.
vd-empty-lede = Lege mit „Neu erstellen" die erste ViewDefinition an.
vd-degraded = Die Liste der View-Definitionen konnte nicht geladen werden.
vd-saved = Gespeichert.
vd-run-failed = Die View konnte nicht ausgeführt werden.
vd-save = Speichern
vd-duplicate = Duplizieren
sql-duplicate-read-failed = Die vorhandenen Artefakte konnten vor dem Duplizieren nicht geprüft werden: { $reason }
sql-duplicate-incomplete = Es konnten nicht alle vorhandenen Artefakte geprüft werden. Die Kopie wurde nicht gespeichert; versuchen Sie es erneut, sobald der Katalog vollständig gelesen werden kann.
vd-delete = Löschen
vd-delete-confirm = View-Definition „{ $name }" löschen? Das kann nicht rückgängig gemacht werden.
vd-delete-failed = Die View-Definition konnte nicht gelöscht werden.
vd-json-heading = Definition (JSON)
vd-run-hint = Läuft während der Eingabe – die Ergebnisse folgen der aktuellen Definition, gespeichert oder nicht
vd-results-heading = Ergebnisse
vd-results-empty = Die View hat keine Zeilen erzeugt.
vd-results-meta = { $rows } Zeilen · { $ms } ms
vd-results-stale = letzter erfolgreicher Lauf
vd-results-running = Abfrage läuft…
vd-pagination-label = View-Definitionsseiten
vd-page-prev = Zurück
vd-page-next = Weiter

## ViewDefinition-Lint-Meldungen und -Fixes (#821): eigene Lokalisierung des
## `/lint`-Handlers für `helios_sof::lint::Diagnostic` — code + args, niemals
## `Diagnostic.message` selbst (immer Englisch, nicht lokalisiert). Die
## Schlüssel `vd-lint-*` tragen den Kebab-Case-Namen von `DiagnosticCode`; ein
## `missing-required`/`wrong-type`-Diagnosewert aus der value[x]-Auswahl einer
## Konstante trägt `$variant` ("missing"/"multiple") statt der generischen
## `$key`/`$expected`+`$found`, unten ausgewählt. Jeder `vd-fix-*`-Schlüssel
## beschriftet einen `Fix`, neben dem Diagnosewert als Ein-Klick-Aktion
## angezeigt.
vd-lint-not-a-view-definition = Kein ViewDefinition: gefunden { $found }
vd-lint-unknown-key = Unbekannter Schlüssel "{ $key }"
vd-lint-missing-required = { $variant ->
    [missing] Eine Konstante muss genau einen Wert setzen
   *[other] Erforderlicher Schlüssel "{ $key }" fehlt
}
vd-lint-wrong-type = { $variant ->
    [multiple] Eine Konstante darf nur einen Wert setzen
   *[other] Erwartet { $expected }, gefunden { $found }
}
vd-lint-empty-required = Der erforderliche Schlüssel "{ $key }" darf nicht leer sein
vd-lint-duplicate-column-name = Doppelter Spaltenname "{ $name }"
vd-lint-multiple-iteration-directives = Ein select darf höchstens eines von forEach, forEachOrNull, repeat setzen (gefunden { $keys })
vd-lint-select-without-output = Ein select muss mindestens eines von column, select oder unionAll enthalten
vd-lint-fhirpath-syntax = FHIRPath-Syntax: { $detail }
vd-lint-undeclared-constant = Nicht deklarierte Konstante "%{ $name }"
vd-lint-unknown-resource-type = Unbekannter Ressourcentyp "{ $found }"
vd-fix-rename-key = Umbenennen zu "{ $to }"
vd-fix-remove-key = "{ $key }" entfernen
vd-fix-set-string = Auf "{ $value }" setzen

## ViewDefinition-Vervollständigung (#821): `vd-editor.js` liest dies einmal
## aus `data-msg-required` von `#vd-editor-grid` — die Markierung, die das
## Vervollständigungselement eines erforderlichen strukturellen Schlüssels
## trägt, clientseitig an seinen `detail`-Text angehängt (`/complete` sendet
## sie nie selbst, da der Endpunkt nicht lokalisiert).
vd-complete-required = erforderlich

## `data-msg-quickfix` von `#vd-editor-grid`: der zugängliche Name des
## Schnellkorrektur-Menüs, das Strg+. neben dem Cursor öffnet, wenn mehrere
## Korrekturen zutreffen.
vd-quickfix-menu = Schnellkorrekturen

## Speichern-mit-Fehlern-Bestätigung des ViewDefinition-Editors (#821):
## `vd-editor.js` wählt eine dieser beiden Renderings von
## `data-msg-save-errors-one`/`-other` von `#vd-editor-grid` und ersetzt den
## literalen Platzhalter `{count}` (den Wert, den `$count` erhielt) durch die
## tatsächliche Anzahl — der Text von `window.confirm` hat keine eigene
## Lokalisierung, das ist der einzige Weg, ihn zu übersetzen. Erscheint nur
## beim Absenden als Save (nicht Duplicate), solange der zuletzt
## abgeschlossene Lint-Durchlauf noch mindestens einen Fehler hat.
vd-save-with-errors-one = Diese View-Definition hat noch { $count } Fehler. Trotzdem speichern?
vd-save-with-errors-other = Diese View-Definition hat noch { $count } Fehler. Trotzdem speichern?

## $sql-run-Ergebnispartial (#752): gemeinsam genutzt von den Playgrounds
## View-Definitionen, SQL-Abfragen und SQL-Views (#839).

sql-run-export = Als Dateien exportieren

## SQL-Abfragen- / SQL-Views-Arbeitsbereiche (#649, editor-first-Layout #839)

sql-queries-new-title = Neue SQL-Abfrage
sql-views-new-title = Neue SQL-View
sql-queries-rail-all-heading = Alle SQL-Abfragen
sql-views-rail-all-heading = Alle SQL-Views
sql-queries-chip = SQL-Abfrage
sql-views-chip = SQL-View
sql-queries-filter = Abfragen filtern
sql-views-filter = Views filtern
sql-queries-rail-empty = Noch keine Abfragen.
sql-views-rail-empty = Noch keine Views.
sql-rail-no-match = Keine Treffer für „{ $filter }“.
sql-rail-clear-filter = Filter entfernen
sql-rail-selection-filtered = Nicht in der nach „{ $filter }“ gefilterten Liste.
sql-queries-empty-title = Noch keine SQL-Abfragen
sql-views-empty-title = Noch keine SQL-Views
sql-queries-empty-lede = Lege mit „Neu erstellen" deine erste Abfrage an. Sie läuft gegen die flachen Tabellen jeder aktiven View-Definition.
sql-views-empty-lede = Lege mit „Neu erstellen" deinen ersten View an. Seine Spalten werden zu einer Tabelle, aus der andere Abfragen und Exporte auswählen können.
sql-queries-editor-heading = SQL
sql-views-editor-heading = View-Definition (SQL)
sql-queries-results-heading = Ergebnisse
sql-views-results-heading = Vorschau
sql-queries-run-failed = Die Abfrage konnte nicht ausgeführt werden.
sql-views-run-failed = Die View konnte nicht ausgeführt werden.
lib-degraded = Die Bibliotheksliste konnte nicht geladen werden.
lib-run-hint = Läuft während der Eingabe – die Ergebnisse folgen dem aktuellen SQL, gespeichert oder nicht
lib-sql-attachment-unreadable = SQL-Attachment nicht lesbar: Die SQL-Karte behält ihren letzten lesbaren Text; Tippen hier repariert es
lib-delete-confirm = „{ $name }" löschen? Das kann nicht rückgängig gemacht werden.
lib-delete-failed = Die Bibliothek konnte nicht gelöscht werden.
lib-details-heading = Details
lib-details-json-heading = Library (JSON)
lib-details-json-note = Das SQL-Attachment (content[].data) ist Teil dieses Dokuments. Die SQL-Karte unten bearbeitet dasselbe Attachment.
lib-details-new-lede = Benennen Sie sie um und lassen Sie relatedArtifact[0] auf eine vorhandene ViewDefinition verweisen.
lib-save-wrong-kind = Der SQL-on-FHIR-Library-Typ muss „{ $code }" sein, um sie hier zu speichern.
lib-save-view-parameters = Ein SQL View kann keine Parameter deklarieren (SQLView-Profil, Library.parameter 0..0). Entfernen Sie parameter[] in Details.

## Parameters-Karte (#841, nur SQL Query)

lib-params-heading = Parameters
lib-params-meta = auf der Library deklariert · die Werte unten gelten nur für diesen Lauf
lib-params-empty = Keine Parameter deklariert. Fügen Sie hier oder in Details einen hinzu.
lib-params-hint = :{ $name } wird im SQL verwendet, ist aber auf der Library nicht deklariert.
lib-params-declare = :{ $name } deklarieren
lib-params-add-toggle = Parameter hinzufügen
lib-params-add-name-label = Name
lib-params-add-type-label = Typ
lib-params-add-submit = Hinzufügen
lib-params-add-invalid-name = Parameternamen müssen ^[A-Za-z][A-Za-z0-9_]*$ entsprechen
lib-params-add-duplicate = Ein Parameter namens { $name } ist bereits deklariert
lib-params-add-unknown-type = Unbekannter Parametertyp
lib-run-waiting = Warten auf einen Wert für { $names } – die Ergebnisse unten stammen vom letzten erfolgreichen Lauf.
lib-run-unknown-table = Unbekannte Tabelle { $name } – Zeile { $line }. Deklarieren Sie sie unter Reads from oder korrigieren Sie den Namen. Ihre SQL-Abfrage ist unverändert; die Ergebnisse unten stammen vom letzten erfolgreichen Lauf.
lib-run-unknown-table-more = Unbekannte Tabelle { $name } – Zeile { $line }.

## Tabellenbereich (#842, beide Arten) — Reads from / Used by / Columns

lib-tables-heading = Liest von
lib-tables-no-alias = (kein Label)
lib-tables-empty = Noch keine Tabellen deklariert.
lib-tables-kind-view-definition = ViewDefinition
lib-tables-kind-value-set = ValueSet
lib-tables-kind-concept-map = ConceptMap
lib-tables-target-not-found = Nicht gefunden
lib-tables-target-not-found-detail = Keine ViewDefinition, SQL View, ValueSet oder ConceptMap entspricht { $resource }. Korrigieren Sie den kanonischen Wert in Details oder entfernen Sie die Zeile.
lib-tables-target-not-a-table = Keine Tabelle
lib-tables-target-not-a-table-detail = Es kann nur eine ViewDefinition, eine SQL View, ein ValueSet oder eine ConceptMap gelesen werden.
lib-tables-target-unresolved = Nicht nachgeschlagen
lib-tables-target-unresolved-detail = Nur die ersten { $max } verschiedenen Abhängigkeiten werden nachgeschlagen.
lib-tables-target-withheld-detail = { $resource } ist keine gespeicherte ViewDefinition oder SQL View. Für die Prüfung auf dem Terminologieserver ist die Suchberechtigung für ValueSet und ConceptMap erforderlich, die diese Sitzung nicht hat.
lib-tables-add-table-label = Tabelle
lib-tables-add-table-placeholder = Tabelle hinzufügen…
lib-tables-add-table-fallback-placeholder = ViewDefinition/{"{"}id{"}"} oder Library/{"{"}id{"}"}
lib-tables-alias-label = Alias
lib-tables-add-submit = Hinzufügen
lib-tables-add-hint = Eine View Definition oder SQL View suchen; der Alias übernimmt standardmäßig ihren Namen.
lib-tables-add-error-required = Wählen Sie eine ViewDefinition oder eine SQL View
lib-tables-add-error-alias-required = Alias ist erforderlich
lib-tables-add-error-alias-invalid = Der Alias muss ^[A-Za-z][A-Za-z0-9_]*$ entsprechen
lib-tables-add-error-alias-duplicate = Der Alias { $alias } ist bereits deklariert
lib-tables-options-empty = Keine Treffer.
lib-tables-unknown = Unbekannte Tabelle
lib-tables-unknown-detail = Wird in der SQL-Abfrage verwendet, ist aber nicht deklariert. Wählen Sie eine ViewDefinition oder SQL View, oder korrigieren Sie den Namen.
lib-tables-declare = { $name } deklarieren
lib-tables-declare-short = Deklarieren
lib-tables-remove-row = { $alias } entfernen

lib-used-by-heading = Verwendet von
lib-used-by-empty = Wird noch von nichts verwendet.
lib-used-by-export-kind = SQL-Export

lib-columns-heading = Spalten
lib-columns-meta-query = was die Abfrage liefert
lib-columns-meta-view = was die View liefert
lib-columns-empty-query = Führen Sie die Abfrage aus, um ihre Spalten zu sehen.
lib-columns-empty-view = Führen Sie die View aus, um ihre Spalten zu sehen.
lib-columns-col-name = Spalte
lib-columns-col-type = Typ
lib-columns-col-from = Von

## SQL-Export-Seiten (#649, #833)

export-start-failed = Der Export konnte nicht gestartet werden.
export-format = Ausgabeformat
export-start = Export starten

## Erstellungsformular des SQL-Export-Generators (#834)

sql-export-name-placeholder = Monatliche Patienten-Flachdateien
sql-export-subjects-legend = Was möchten Sie exportieren?
sql-export-subjects-heading = Elemente
sql-export-filter-all = Alle
sql-export-filter-view-definitions = ViewDefinitions
sql-export-filter-queries = Abfragen
sql-export-filter-views = Views
sql-export-filter-subjects = Elemente filtern
sql-export-select-all = Alle auswählen
sql-export-col-subject = Element
sql-export-col-kind = Typ
sql-export-col-status = Status
sql-export-selected-count = { $selected } von { $total } ausgewählt
sql-export-format-ndjson-hint = Ein JSON-Objekt pro Zeile. Läuft gut in Pipelines.
sql-export-format-csv-hint = Kopfzeile plus eine Zeile pro Datensatz. Öffnet sich in jeder Tabellenkalkulation.
sql-export-format-json-hint = Ein einzelnes JSON-Array pro Ausgabe. Am einfachsten von Hand zu prüfen.
sql-export-format-parquet-hint = Spaltenorientiert und typisiert. Am besten für Analyse-Engines geeignet.
sql-export-empty-heading = Noch nichts zu exportieren
sql-export-empty-body = Jede gespeicherte ViewDefinition, SQL-Abfrage und SQL-View erscheint hier als exportierbares Element. Legen Sie zuerst eines an.
sql-export-filter-empty = Keine Elemente gefunden

## SQL-Export-Generator — „Eingrenzen" und „Erweitert" (#836)

sql-export-narrow-title = Eingrenzen
sql-export-narrow-meta = optional — leer lassen, um alles zu exportieren
sql-export-field-patients = Patienten
sql-export-field-patients-placeholder = Patienten suchen
sql-export-field-patients-hint = Suchen Sie nach Vorname, Nachname oder exaktem Identifier. Leer lassen, um alle Patienten zu exportieren.
sql-export-field-patients-fallback-placeholder = FHIR-IDs der Patienten
sql-export-field-patients-fallback-hint = Geben Sie exakte logische FHIR-IDs durch Kommas oder Zeilenumbrüche getrennt ein. Leer lassen, um alle Patienten zu exportieren.
sql-export-field-patients-id-only-hint = Suchen Sie nach einer exakten FHIR-ID. Leer lassen, um alle Patienten zu exportieren.
sql-export-field-groups = Gruppen
sql-export-field-groups-placeholder = Gruppen suchen
sql-export-field-groups-hint-r4 = Suchen Sie nach exakter FHIR-ID oder Identifier.
sql-export-field-groups-hint-r5 = Suchen Sie nach Namen, exakter FHIR-ID oder Identifier.
sql-export-field-groups-fallback-placeholder = FHIR-IDs der Gruppen
sql-export-field-groups-fallback-hint = Geben Sie exakte FHIR-IDs oder Identifier durch Kommas oder Zeilenumbrüche getrennt ein.
sql-export-group-options-empty = Keine passenden Gruppen gefunden.
sql-export-field-since = Seit
sql-export-since-all = Gesamter Zeitraum
sql-export-since-day = Letzter Tag
sql-export-since-week = Letzte 7 Tage
sql-export-since-month = Letzte 4 Wochen
sql-export-since-custom = Benutzerdefiniert
sql-export-field-since-custom = Benutzerdefinierter Zeitpunkt
sql-export-since-invalid = Geben Sie einen gültigen FHIR-Zeitpunkt ein, zum Beispiel 2026-08-01T00:00:00Z.
sql-export-patient-invalid = Geben Sie nur gültige logische Patient-IDs ein, getrennt durch Kommas oder Zeilenumbrüche.
sql-export-group-invalid = Geben Sie nur gültige logische Group-IDs ein, getrennt durch Kommas oder Zeilenumbrüche.
sql-export-advanced = Erweitert
sql-export-field-tracking-id = Tracking-ID
sql-export-field-tracking-id-hint = Optionale Kennzeichnung für Ihre eigenen Unterlagen, für jedes Format. Wird in den Exportdetails angezeigt und nach Abschluss als clientTrackingId zurückgegeben.
sql-export-tracking-id-too-long = Die Tracking-ID darf höchstens 200 Zeichen lang sein.
sql-export-field-header = Kopfzeile einschließen
sql-export-field-header-hint = (nur CSV — wird für andere Formate ignoriert)

## Liste der aktiven SQL-Exporte und Auftragskarten (#833)

sql-export-new = Neuer SQL-Export
sql-export-unavailable = Das Storage-Backend hostet keinen Settings-Store; SQL-Exportaufträge können nicht verfolgt werden.
sql-export-none = Noch keine SQL-Exporte. Wählen Sie „Neuer SQL-Export", um einen zu starten.
sql-export-store-error = Der Export wurde gestartet, konnte dieser Liste aber nicht hinzugefügt werden. Auftrags-ID:
sql-export-summary-count = { $count ->
    [one] { $count } Export
   *[other] { $count } Exporte
} · { $running } laufend
sql-export-select-subject = Wählen Sie mindestens ein Element aus.
sql-export-unknown-subject = Ein oder mehrere ausgewählte Elemente sind nicht mehr verfügbar. Aktualisieren Sie die Seite und versuchen Sie es erneut.
sql-export-cancelled-reason = der Server kennt diesen Auftrag nicht mehr
sql-export-status-in-progress = Läuft
sql-export-status-complete = Abgeschlossen
sql-export-status-failed = Fehlgeschlagen
sql-export-status-cancelled = Abgebrochen
sql-export-view-files = Dateien anzeigen
sql-export-cancel = Abbrechen
sql-export-retry = Erneut versuchen
sql-export-run-again = Erneut ausführen
sql-export-remove = Aus der Liste entfernen
sql-export-more-actions = Weitere Aktionen
sql-export-copy-job-id = Auftrags-ID kopieren
sql-export-copied = Kopiert
sql-export-progress-waiting = Warten auf den ersten Statusbericht …
sql-export-writing = Schreibt { $name }
sql-export-subjects-progress = { $total ->
    [one] { $done } von { $total } Element
   *[other] { $done } von { $total } Elementen
}
sql-export-started = gestartet
sql-export-finished-in = fertig in
sql-export-cancelled-at = abgebrochen um
sql-export-status-unavailable = Status nicht verfügbar
sql-export-format-ndjson = NDJSON
sql-export-format-csv = CSV
sql-export-format-json = JSON
sql-export-format-parquet = Parquet
sql-export-subjects-count = { $count ->
    [one] { $count } Element
   *[other] { $count } Elemente
}
sql-export-kind-view-definition = { $count ->
    [one] { $count } ViewDefinition
   *[other] { $count } ViewDefinitions
}
sql-export-kind-sql-query = { $count ->
    [one] { $count } SQL Query
   *[other] { $count } SQL Queries
}
sql-export-kind-sql-view = { $count ->
    [one] { $count } SQL View
   *[other] { $count } SQL Views
}
sql-export-files-count = { $count ->
    [one] { $count } Datei
   *[other] { $count } Dateien
}

## Auftrags-Detailseite (#835)

sql-export-detail-finished = Abgeschlossen
sql-export-detail-failed = Fehlgeschlagen
sql-export-detail-cancelled = Abgebrochen
sql-export-detail-started = Gestartet
sql-export-detail-after = nach
sql-export-failure-subject = Der Export stoppte beim Element
sql-export-failure-generic = Der Export ist fehlgeschlagen:
sql-export-detail-job-heading = Auftrag
sql-export-detail-field-job-id = Auftrags-ID
sql-export-detail-field-format = Format
sql-export-detail-field-started = Gestartet
sql-export-detail-field-duration = Dauer
sql-export-detail-field-subjects = Elemente
sql-export-detail-header-included = mit Kopfzeile
sql-export-detail-header-omitted = ohne Kopfzeile
sql-export-detail-outputs-heading = Ausgabedateien
sql-export-detail-col-output = Ausgabe
sql-export-detail-col-subject = Element
sql-export-detail-col-files = Dateien
sql-export-detail-outputs-empty = Der Auftrag hat keine Ausgabedateien erzeugt.

## #837: Parameterwerte je SQL-Query im SQL-Export-Formular
sql-export-param-count = { $count ->
    [one] { $count } Parameter
   *[other] { $count } Parameter
}
sql-export-param-required = Dieser Wert ist erforderlich.
sql-export-param-type-mismatch = Erwartet wurde ein Wert vom Typ { $type }.
sql-export-param-required-chip = erforderlich
sql-export-toggle-values = Werte ein- oder ausblenden
sql-export-values-missing-one = { $count } Wert fehlt
sql-export-values-missing-other = { $count } Werte fehlen

## partials/sql_parameter_fields.html (#837) — gemeinsam mit dem
## Parameterformular der SQL-Query-Seite
sql-param-default = Standardwert

## Administrative HTS-UI (crates/hts-ui) — Phase-1-Stubs
##
## Schlüssel für die HTS-UI folgen der Konvention
## hts-<seite>-<rolle>-<control>. Diese Stubs decken Base-Layout,
## Seitennavigation und den Dashboard-Platzhalter der Phase-1-Blocker-Slice ab.
## Sie müssen paritätisch zu en/es/main.ftl bleiben.

-hts-app-name = Helios Terminologieserver
hts-app-title = { -hts-app-name }

hts-nav-section-work = Terminologie
hts-nav-section-tools = Werkzeuge
hts-nav-section-server = Server
hts-nav-home = Startseite
hts-nav-code-systems = Codesysteme
hts-nav-value-sets = Wertemengen
hts-nav-concept-maps = Konzeptzuordnungen
hts-nav-operations = Operationen
hts-nav-import = Import

hts-fhir-version-heading = FHIR-Version
hts-fhir-version = FHIR { $version }

hts-home-title = Startseite
hts-home-subtitle = Zustand des Terminologieservers, Katalogbestand und Schnellaktionen.

## Dashboard-Zeilen (visuell verborgen, nur für Screenreader).

hts-home-row-status = Serverstatus

## Dashboard-Kacheln.

hts-home-tile-status = Status
hts-home-tile-uptime = Laufzeit
hts-home-tile-loaded-systems = Geladene Codesysteme
hts-home-tile-loaded-systems-hint = Aus TerminologyCapabilities.codeSystem[]
hts-home-tile-requests = Anfragen
hts-home-tile-metrics-hint = Seit Serverstart

## Anfragerate-Diagramm der Startseite (Design-Dokument §7.1). Zeigt eine aus
## den kumulativen `/metrics`-Zählern gebildete Rate, die nur erfasst wird,
## solange diese Seite geöffnet ist — daher braucht jeder „nichts zu
## zeichnen“-Zustand einen eigenen Text.

hts-home-chart-title = Anfragen pro Minute
hts-home-chart-window = Zeitfenster des Diagramms
hts-home-chart-series = Statusklasse
hts-home-chart-window-15m = 15 Min.
hts-home-chart-window-1h = 1 Std.
hts-home-chart-window-6h = 6 Std.
hts-home-chart-series-all = Alle
hts-home-chart-series-2xx = 2xx
hts-home-chart-series-4xx = 4xx
hts-home-chart-series-5xx = 5xx
hts-home-chart-empty-unreachable = /metrics ist nicht erreichbar – es kommen keine neuen Messwerte an.
hts-home-chart-empty-none = Noch keine Messwerte erfasst.
hts-home-chart-empty-first = Erstes Intervall wird erfasst — eine Rate benötigt zwei Messwerte.
hts-home-chart-empty-window = Keine Messwerte in diesem Zeitfenster. Die Erfassung läuft nur, solange diese Seite geöffnet ist.
hts-home-chart-axis-now = jetzt
hts-home-chart-axis-minutes = -{ $n } Min.
hts-home-chart-axis-hours = -{ $n } Std.

## `status`-Werte aus /health, per Schlüssel übersetzbar.

hts-home-status-ok = OK

## Degradiert-Banner (Design-Dokument §7-Kontrakt).

hts-degraded-title = Das Terminologie-Backend ist nicht vollständig verfügbar
hts-degraded-body = Einige Kacheln werden ausgeblendet, bis HTS wieder erreichbar ist. Interaktive Bedienelemente sind auf betroffenen Seiten deaktiviert.
hts-degraded-reason-client-build = Der ausgehende HTTP-Client konnte nicht erstellt werden.
hts-degraded-reason-upstream-down = Der Terminologieserver ist nicht erreichbar.
hts-degraded-reason-upstream-timeout = Der Terminologieserver hat nicht rechtzeitig geantwortet.
hts-degraded-reason-upstream-error = Der Terminologieserver hat einen Fehlerstatus zurückgegeben.
hts-degraded-reason-upstream-shape = Der Terminologieserver hat eine Antwort in unerwarteter Form zurückgegeben.
hts-degraded-reason-bootstrapping = Der Terminologieserver lädt noch seine Ausgangsdaten.
hts-degraded-reason-unknown = Der Terminologieserver ist vorübergehend nicht verfügbar.

## Dialekt-Chip (Topbar, sitzungsweiter displayLanguage / Accept-Language — §7.1).


## OperationOutcome-Partial (gemeinsam — §7 / §11).

hts-outcome-severity = Schweregrad: { $severity }
hts-outcome-request-id = Anfrage-ID: { $id }
hts-outcome-code-not-found = Die angeforderte Ressource wurde nicht gefunden.
hts-outcome-code-invalid = Die Anfrage wurde als ungültig zurückgewiesen.
hts-outcome-code-too-costly = Die angeforderte Operation wurde als zu teuer zurückgewiesen.
hts-outcome-code-unknown = Der Server hat ein Problem gemeldet, das die UI nicht kennt.
hts-degraded-since = Seit { $timestamp }

## HTS Slice B — CodeSystem-Browser + Detailansicht mit eingebettetem Workbench
## (Design-Dokument §7.2 + §7.3). Jeder Schlüssel hat ein Pendant in en/es/main.ftl.

## CodeSystem-Statuspillen (Browser-Zeilen und Detail-Kopfzeile).

hts-cs-status-draft = Entwurf
hts-cs-status-active = aktiv
hts-cs-status-retired = zurückgezogen
hts-cs-status-unknown = unbekannt

## CodeSystem-Browserseite.

hts-cs-browser-title = Codesysteme
hts-cs-browser-subtitle = Durchsuche den CodeSystem-Katalog des Terminologieservers und öffne eine Zeile, um Metadaten und Workbench einzusehen.
hts-cs-browser-filter-legend = CodeSysteme filtern
hts-cs-browser-filter-url = Kanonische URL
hts-cs-browser-filter-version = Version
hts-cs-browser-filter-name = Name
hts-cs-browser-filter-title = Titel
hts-cs-browser-filter-status = Status
hts-cs-browser-filter-reset = Zurücksetzen
hts-cs-browser-empty = Keine CodeSysteme entsprechen diesen Filtern.
hts-cs-browser-load-more = Mehr laden
hts-cs-browser-showing-count = Es werden { $count ->
    [one] { $count } CodeSystem angezeigt
   *[other] { $count } CodeSysteme angezeigt
}
hts-cs-browser-table-caption = CodeSysteme, die zu den aktiven Filtern passen.
hts-cs-browser-column-url = URL
hts-cs-browser-column-version = Version
hts-cs-browser-column-title = Titel
hts-cs-browser-column-status = Status
hts-cs-browser-column-name = Name

## Phase 5 — HTS-Suchformular: gemeinsame Zeichenketten (CS / VS / CM).

hts-search-rail-label = Suchfilter
hts-search-rail-heading = Filter
hts-facet-status-any = Jeder Status

## CodeSystem-Detailseite.

hts-cs-detail-title = { $name } · CodeSystem
hts-cs-detail-title-fallback = CodeSystem
hts-cs-detail-eyebrow = CodeSystem
hts-cs-detail-section-identity = Identität
hts-cs-detail-section-content = Inhalt
hts-cs-detail-content-mode = Inhaltsmodus
hts-cs-detail-count = Anzahl Konzepte
hts-cs-detail-publisher = Herausgeber
hts-cs-detail-jurisdiction = Zuständigkeit
hts-cs-detail-supersedes = Ersetzt
hts-cs-detail-superseded-by = Ersetzt durch
hts-cs-detail-tabs-label = CodeSystem-Workbench-Abschnitte
hts-cs-detail-tab-lookup = Nachschlagen
hts-cs-detail-tab-validate = Validieren
hts-cs-detail-tab-subsumes = Subsumption
hts-cs-detail-result-empty = Führe die Operation aus, um das Ergebnis hier zu sehen.

## $lookup-Formular + Ergebnisbeschriftungen.

hts-cs-lookup-heading = Konzept nachschlagen
hts-cs-lookup-code = Code
hts-cs-lookup-version = Version
hts-cs-lookup-display-language = Anzeigesprache
hts-cs-lookup-display-language-placeholder = z. B. de-DE
hts-cs-lookup-properties-legend = Eigenschaften
hts-cs-lookup-designations = Bezeichnungen
hts-cs-lookup-properties = Eigenschaften
hts-cs-lookup-no-match = HTS hat kein passendes Konzept zurückgegeben.

## $validate-code-Formular + Ergebnisbeschriftungen.

hts-cs-validate-heading = Code validieren
hts-cs-validate-mode-legend = Eingabemodus
hts-cs-validate-mode-code = Einzelcode
hts-cs-validate-mode-coding = Coding
hts-cs-validate-code-legend = Einzelcode
hts-cs-validate-code = Code
hts-cs-validate-display = Anzeige
hts-cs-validate-coding-legend = Coding
hts-cs-validate-coding-system = System
hts-cs-validate-coding-code = Code
hts-cs-validate-coding-display = Anzeige
hts-cs-validate-badge-true = gültig
hts-cs-validate-badge-false = ungültig
hts-cs-validate-message = Meldung

## $subsumes-Formular + Ergebnisbeschriftungen.

hts-cs-subsumes-heading = Subsumption prüfen
hts-cs-subsumes-scoped-system = System (festgelegt)
hts-cs-subsumes-code-a = Code A
hts-cs-subsumes-code-b = Code B
hts-cs-subsumes-outcome-equivalent = Die Codes sind äquivalent.
hts-cs-subsumes-outcome-subsumes = Code A subsumiert Code B.
hts-cs-subsumes-outcome-subsumed-by = Code A wird von Code B subsumiert.
hts-cs-subsumes-outcome-not-subsumed = Keiner der Codes subsumiert den anderen.

## Geteilte Workbench-Chrome (auch für Slice C/D/E).

hts-workbench-run = Ausführen
hts-workbench-raw-response = Rohanfrage und -antwort
hts-workbench-copy-url = Anfrage-URL
hts-workbench-request-body = Anfragekörper
hts-workbench-response-body = Antwortkörper

## Zusätzlicher Degradiert-Grund für 404 beim CodeSystem-Read (§7.3).

hts-degraded-reason-upstream-not-found = Der Terminologieserver hat diese Ressource nicht gefunden.

## HTS Slice C — ValueSet-Browser + Detailseite mit $expand-Werkbank
## (design doc §7.4 + §7.4.1). Jeder Schlüssel hat ein Pendant in en/es/main.ftl.

## Statusabzeichen für ValueSet.

hts-vs-status-draft = Entwurf
hts-vs-status-active = aktiv
hts-vs-status-retired = zurückgezogen
hts-vs-status-unknown = unbekannt

## VS-Browser-Seite.

hts-vs-browser-title = ValueSets
hts-vs-browser-subtitle = Durchsuche den ValueSet-Katalog des Terminologieservers und öffne eine Zeile, um Metadaten oder eine Expansion einzusehen.
hts-vs-browser-filter-legend = ValueSets filtern
hts-vs-browser-filter-url = Kanonische URL
hts-vs-browser-filter-version = Version
hts-vs-browser-filter-name = Name
hts-vs-browser-filter-title = Titel
hts-vs-browser-filter-status = Status
hts-vs-browser-filter-reset = Zurücksetzen
hts-vs-browser-empty = Keine ValueSets für diese Filter.
hts-vs-browser-load-more = Mehr laden
hts-vs-browser-showing-count = Zeige { $count ->
    [one] { $count } ValueSet
   *[other] { $count } ValueSets
}
hts-vs-browser-table-caption = ValueSets, die den aktiven Filtern entsprechen.
hts-vs-browser-column-url = URL
hts-vs-browser-column-version = Version
hts-vs-browser-column-title = Titel
hts-vs-browser-column-status = Status
hts-vs-browser-column-name = Name

## VS-Detailseite.

hts-vs-detail-title = { $name } · ValueSet
hts-vs-detail-title-fallback = ValueSet
hts-vs-detail-eyebrow = ValueSet
hts-vs-detail-section-identity = Identität
hts-vs-detail-section-governance = Verwaltung
hts-vs-detail-publisher = Herausgeber
hts-vs-detail-jurisdiction = Zuständigkeit
hts-vs-detail-immutable = Unveränderlich
hts-vs-detail-immutable-yes = ja
hts-vs-detail-immutable-no = nein
hts-vs-detail-purpose = Zweck
hts-vs-detail-copyright = Urheberrecht
hts-vs-detail-tabs-label = ValueSet-Werkbank-Abschnitte
hts-vs-detail-tab-expand = Expandieren
hts-vs-detail-result-empty = Führe die Operation aus, um das Ergebnis hier zu sehen.

## $expand — Formular und Ergebnisse.

hts-vs-expand-heading = Diesen ValueSet expandieren
hts-vs-expand-scoped-valueset = ValueSet (fixiert)
hts-vs-expand-filter = Filter
hts-vs-expand-filter-placeholder = Code oder Anzeigetext
hts-vs-expand-count = count
hts-vs-expand-offset = offset
hts-vs-expand-display-language = Anzeigesprache
hts-vs-expand-display-language-placeholder = z. B. de-DE
hts-vs-expand-flags-legend = Optionen
hts-vs-expand-active-only = Nur aktive Konzepte
hts-vs-expand-include-designations = Designationen einschließen
hts-vs-expand-mode-legend = Ergebnisformat
hts-vs-expand-mode-flat = Flach
hts-vs-expand-mode-tree = Baum
hts-vs-expand-use-supplement-legend = Ergänzungen anwenden
hts-vs-expand-use-supplement-placeholder = Kanonische URL
hts-vs-expand-advanced-summary = Erweitert
hts-vs-expand-date = Datum
hts-vs-expand-date-placeholder = ISO 8601 (z. B. 2025-06-01)
hts-vs-expand-property-legend = Eigenschaften
hts-vs-expand-property-placeholder = Eigenschaftscode
hts-vs-expand-tx-resource-legend = tx-resource
hts-vs-expand-tx-resource-placeholder = Kanonische URL oder Referenz
hts-vs-expand-system-version-legend = system-version
hts-vs-expand-system-version-placeholder = System|Version
hts-vs-expand-check-system-version-legend = check-system-version
hts-vs-expand-force-system-version-legend = force-system-version
hts-vs-expand-default-valueset-version = default-valueset-version
hts-vs-expand-threshold = Too-costly-Schwelle
hts-vs-expand-ceiling-tooltip = UI-Obergrenze: { $ceiling } (höhere Werte werden verworfen)
hts-vs-expand-ceiling-note = Obergrenze: { $ceiling }
hts-vs-expand-ceiling-warning-title = Schwelle über der UI-Obergrenze
hts-vs-expand-ceiling-warning-body = Schwelle { $requested } liegt über der UI-Obergrenze — der Header wurde nicht angehängt.
hts-vs-expand-ceiling-value = Obergrenze: { $ceiling }
hts-vs-expand-too-costly-title = Expansion als zu teuer abgelehnt
hts-vs-expand-too-costly-body = HTS hat die Expansion oberhalb der aktuellen Schwelle abgelehnt. Höher setzen und erneut versuchen, oder den Filter enger fassen.
hts-vs-expand-raise-threshold = Schwelle anheben auf
hts-vs-expand-raise-submit = Erneut versuchen
hts-vs-expand-tree-label = zeige den ganzen Baum { $count ->
    [one] { $count } Blatt
   *[other] { $count } Blätter
}
hts-vs-expand-total-label = insgesamt { $total }
hts-vs-expand-total-unknown = insgesamt (unbekannt)
hts-vs-expand-offset-label = offset { $offset }
hts-vs-expand-filter-no-match = Kein Element entspricht dem Filter "{ $filter }".
hts-vs-expand-no-members = Diese Expansion enthält keine Elemente.
hts-vs-expand-column-code = Code
hts-vs-expand-column-display = Anzeige
hts-vs-expand-column-system = System
hts-vs-expand-load-more = Mehr laden
hts-vs-expand-echoed-parameters = Echo-Parameter

## HTS Slice D — ConceptMap-Browser und Detail mit eingebettetem
## $translate-Workbench (Designdokument §7.5). Jeder Schlüssel hat ein
## Pendant in en/es/main.ftl.

## ConceptMap-Status-Pillen.

hts-cm-status-draft = Entwurf
hts-cm-status-active = aktiv
hts-cm-status-retired = ausgemustert
hts-cm-status-unknown = unbekannt

## CM-Browser-Seite.

hts-cm-browser-title = ConceptMaps
hts-cm-browser-subtitle = Durchsuche den Katalog der ConceptMaps auf dem Terminologieserver und öffne eine Zeile, um Metadaten anzuzeigen oder eine Übersetzung auszuführen.
hts-cm-browser-filter-legend = ConceptMaps filtern
hts-cm-browser-filter-url = Kanonische URL
hts-cm-browser-filter-name = Name
hts-cm-browser-filter-title = Titel
hts-cm-browser-filter-status = Status
hts-cm-browser-filter-hint = Quell- und Ziel-Canonicals stehen nicht als Filter zur Verfügung: HTS akzeptiert bei der ConceptMap-Suche nur url, version, name, title und status und ignoriert alles andere. Filtern Sie nach URL oder Name und lesen Sie dann die Spalte Zuordnung.
hts-cm-browser-filter-reset = Zurücksetzen
hts-cm-browser-empty = Keine ConceptMaps entsprechen diesen Filtern.
hts-cm-browser-load-more = Mehr laden
hts-cm-browser-showing-count = { $count ->
    [one] { $count } ConceptMap wird angezeigt
   *[other] { $count } ConceptMaps werden angezeigt
}
hts-cm-browser-table-caption = ConceptMaps, die den aktiven Filtern entsprechen.
hts-cm-browser-column-url = URL
hts-cm-browser-column-title = Titel
hts-cm-browser-column-status = Status
hts-cm-browser-column-name = Name
hts-cm-browser-column-source = Quellsystem
hts-cm-browser-column-target = Zielsystem
hts-cm-browser-column-mapping = Zuordnung
hts-cm-browser-mapping-source-prefix = Q:
hts-cm-browser-mapping-target-prefix = Z:

## CM-Detailseite.

hts-cm-detail-title = { $name } · ConceptMap
hts-cm-detail-title-fallback = ConceptMap
hts-cm-detail-eyebrow = ConceptMap
hts-cm-detail-section-identity = Identität
hts-cm-detail-section-mapping = Mapping
hts-cm-detail-publisher = Herausgeber
hts-cm-detail-jurisdiction = Zuständigkeit
hts-cm-detail-purpose = Zweck
hts-cm-detail-source-uri = Quelle
hts-cm-detail-target-uri = Ziel
hts-cm-detail-group-count = Gruppen
hts-cm-detail-tabs-label = Workbench-Bereiche der ConceptMap
hts-cm-detail-tab-translate = Übersetzen
hts-cm-detail-result-empty = Führe die Operation aus, um das Ergebnis hier zu sehen.

## $translate-Formular und -Ergebnisse.

hts-cm-translate-heading = Einen Code übersetzen
hts-cm-translate-scoped-map = ConceptMap (fest)
hts-cm-translate-direction-legend = Richtung
hts-cm-translate-direction-forward = Vorwärts
hts-cm-translate-direction-reverse = Rückwärts
hts-cm-translate-source-legend = Quellcodierung
hts-cm-translate-source-system = System
hts-cm-translate-source-system-placeholder = kanonische URL
hts-cm-translate-source-code = Code
hts-cm-translate-source-display = Anzeige
hts-cm-translate-source-display-placeholder = optional
hts-cm-translate-reverse-legend = Rückwärts-Quelle
hts-cm-translate-target-code = Zielcode
hts-cm-translate-target-code-hint = Im Rückwärtsmodus erforderlich.
hts-cm-translate-target-legend = Ziel-Einschränkungen
hts-cm-translate-target-system = Zielsystem
hts-cm-translate-target-system-placeholder = kanonische URL
hts-cm-translate-source-url = Quell-ValueSet
hts-cm-translate-source-url-placeholder = kanonische URL (optional)
hts-cm-translate-target-url = Ziel-ValueSet
hts-cm-translate-target-url-placeholder = kanonische URL (optional)
hts-cm-translate-date = Datum
hts-cm-translate-date-placeholder = ISO 8601 (z. B. 2025-06-01)
hts-cm-translate-submit = Übersetzen
hts-cm-translate-matches-count = { $count ->
    [one] { $count } Treffer
   *[other] { $count } Treffer
}
hts-cm-translate-no-matches = Keine Treffer für diese Quelle.
hts-cm-translate-column-code = Code
hts-cm-translate-column-system = System
hts-cm-translate-column-display = Anzeige
hts-cm-translate-column-mapping = { $kind ->
    [equivalence] Äquivalenz
    [relationship] Beziehung
   *[other] Mapping
}
hts-cm-translate-column-origin = Ursprung

## HTS Slice E -- Standalone-Operations-Workbench (design doc s7.6).






hts-vs-expand-advanced = Erweiterte Parameter
hts-vs-expand-total = Gesamt { $n }





## Slice F — Import (§7.7). Erste Uebersetzung; im i18n-Review pruefen
## (# TODO(F): review de).

hts-import-title = Terminologie importieren
hts-import-heading = Terminologie importieren
hts-import-help = Sende ein FHIR-Bundle als JSON. HTS akzeptiert CodeSystem, ValueSet und ConceptMap in einem POST.
hts-import-source-legend = Quelle
hts-import-source-paste = JSON einfuegen
hts-import-source-file = Datei hochladen
hts-import-bundle-textarea-label = FHIR-Bundle (JSON)
hts-import-bundle-file-label = Bundle-Datei (JSON)
hts-import-submit = Importieren
hts-import-status-empty = Es wurde noch kein Import gesendet.
hts-import-status-success = Import abgeschlossen
hts-import-status-partial = Import teilweise erfolgreich
hts-import-status-rejected = Import abgelehnt
hts-import-status-timed-out = Zeitueberschreitung beim Import
hts-import-status-too-large = Bundle zu gross
hts-import-counts-heading = Anzahl pro Ressource
hts-import-counts-created = Erstellt / aktualisiert
hts-import-resource-code-system = CodeSystem
hts-import-resource-value-set = ValueSet
hts-import-resource-concept-map = ConceptMap
hts-import-resource-concept = Eingefuegte Konzepte
hts-import-issues-heading = { $n ->
    [one] { $n } Hinweis
   *[other] { $n } Hinweise
}
hts-import-too-large-hint = Die Anfrage hat das Serverlimit ueberschritten. Teile das Bundle in kleinere Batches auf und versuche es erneut.
hts-import-empty-bundle-error = Bitte ein JSON-Bundle einfuegen, bevor du absendest.
hts-import-invalid-json-error = Der uebermittelte Inhalt ist kein gueltiges JSON.

# Import in Schritten (V3, #551): Quelle waehlen, pruefen, Ergebnis.
# Schritt 2 zeigt bewusst keine Anzahlen: HTS liefert sie erst in der
# Antwort auf POST /import.
hts-import-step-source = Quelle waehlen
hts-import-step-review = Pruefen
hts-import-step-result = Ergebnis
hts-import-file-hint = Nur JSON. Die Datei wird im Browser gelesen und in das Bundle-Feld unten kopiert; gesendet wird erst beim Absenden.
hts-import-drop-hint = Bundle-JSON-Datei hier ablegen
hts-import-drop-browse = oder klicken zum Durchsuchen
hts-import-reading = Datei wird gelesen…
hts-import-read-failed = Die Datei konnte nicht gelesen werden.
hts-import-file-too-large = Datei ueberschreitet das Limit von ~7,5 MiB fuer URL-kodierte Uebermittlung.
hts-import-file-loaded = Datei geladen: {"{name}"}
hts-import-bundle-hint = Das Bundle wird an POST /import auf dem Terminologieserver gesendet. Vorhandene Ressourcen werden ueber url + version zugeordnet.
hts-import-review-target = Zielserver
hts-import-review-request = Anfrage
hts-import-review-accepted = Akzeptierte Ressourcen
hts-import-review-accepted-value = CodeSystem, ValueSet, ConceptMap
hts-import-review-existing = Vorhandene Ressourcen
hts-import-review-existing-value = Werden an Ort und Stelle aktualisiert, wenn url und version uebereinstimmen.
hts-import-review-note = Vor dem Absenden wird nichts geschrieben. Wie viele Ressourcen tatsaechlich angelegt wurden, meldet der Server im Ergebnis unten.
hts-import-counts-resource = Ressource
hts-import-raw-toggle = Rohantwort
hts-import-rejected-note = Es wurde nichts in den Terminologiespeicher geschrieben.
hts-import-timed-out-note = Beim Server ist die Zeit abgelaufen, bevor der Import fertig war (HTTP 408). Ein Teil des Bundles ist moeglicherweise bereits gespeichert.
hts-import-http-status-note = Der Server hat mit HTTP { $status } ohne OperationOutcome geantwortet.
hts-import-tag-success = Erfolg
hts-import-tag-partial = Teilweise
hts-import-tag-error = Fehler

## Slice G — Diagnose (§7.9). Erste Uebersetzung; im i18n-Review pruefen
## (# TODO(G): review de).


# Konzept-Informationsebene (Richtung B, "Konzept zuerst").
# Das Konzept ist ein Objekt erster Ordnung mit eigenem Permalink unter
# /ui/hts/concepts?system=...&code=..., dargestellt in drei Panels:
# Identitaet, Zuordnungen (ueber alle gespeicherten ConceptMaps) und Subsumption.
hts-concept-title = Konzept
hts-concept-lede = Ein Code aus jedem Blickwinkel, den der Terminologieserver beantworten kann: was er ist, worauf er abgebildet wird und wo er in der Hierarchie steht.
hts-concept-open = Konzept öffnen
hts-concept-panel-loading = Wird geladen
hts-concept-panel-open = Dieses Panel öffnen

hts-concept-identity-heading = Identität
hts-concept-status-active = Aktiv
hts-concept-status-inactive = Inaktiv
hts-concept-status-unreported = Aktivität nicht gemeldet
hts-concept-field-system = System
hts-concept-field-code = Code
hts-concept-field-display = Anzeigetext
hts-concept-field-code-system-name = Name des CodeSystem
hts-concept-field-version = Version
hts-concept-field-selectability = Auswählbarkeit
hts-concept-selectability-abstract = Abstrakt (nicht auswählbar)
hts-concept-selectability-selectable = Auswählbar
hts-concept-field-definition = Definition
hts-concept-field-neighbours = Nachbarn in der Hierarchie
hts-concept-field-used-supplements = Angewandte Ergänzungen
hts-concept-designations-heading = Bezeichnungen
hts-concept-designations-value = Bezeichnung
hts-concept-designations-language = Sprache
hts-concept-designations-use = Verwendung
hts-concept-properties-heading = Eigenschaften
hts-concept-properties-code = Eigenschaft
hts-concept-properties-value = Wert
hts-concept-raw-response = Rohantwort

hts-concept-mappings-heading = Zuordnungen
hts-concept-mappings-direction-forward = Zuordnungen, in denen dieses Konzept die Quelle ist, über alle gespeicherten ConceptMaps hinweg.
hts-concept-mappings-direction-reverse = Zuordnungen, in denen dieses Konzept das Ziel ist, über alle gespeicherten ConceptMaps hinweg.
hts-concept-mappings-switch-forward = Zuordnungen von diesem Konzept anzeigen
hts-concept-mappings-switch-reverse = Zuordnungen auf dieses Konzept anzeigen
hts-concept-mappings-empty = Keine ConceptMap bildet dieses Konzept ab.
hts-concept-mappings-vocabulary = Zuordnungsvokabular
hts-concept-mappings-vocabulary-equivalence = equivalence (R4 / R4B)
hts-concept-mappings-vocabulary-relationship = relationship (R5 / R6)
hts-concept-mappings-vocabulary-unknown = Nicht gemeldet
hts-concept-mappings-unattributable = Der Server ordnet Treffer im Rückwärtsmodus keiner Quellzuordnung zu, daher lässt sich die Herkunft nicht anzeigen. Wechseln Sie in die Vorwärtsrichtung, um zu sehen, aus welcher ConceptMap jede Zuordnung stammt.
hts-concept-mappings-origin = Herkunftszuordnung
hts-concept-mappings-column-code = Code
hts-concept-mappings-column-system = System
hts-concept-mappings-column-display = Anzeigetext
hts-concept-mappings-column-mapping = Beziehung

hts-concept-relations-heading = Subsumption
hts-concept-relations-lede = Jede Zeile ist eine Subsumptionsprüfung. Der Vorfahrenkandidat wird immer als Code A gesendet, sodass eine in sich stimmige Hierarchie jedes Mal "subsumes" antwortet.
hts-concept-relation-parent = Übergeordnet
hts-concept-relation-child = Untergeordnet
hts-concept-relation-manual = Verglichen
hts-concept-relations-column-relation = Beziehung
hts-concept-relations-column-question = Gestellte Frage
hts-concept-relations-column-outcome = Ergebnis
hts-concept-relations-subsumes-verb = subsumiert
hts-concept-subsumes-outcome-equivalent = Gleichwertig
hts-concept-subsumes-outcome-subsumes = Subsumiert
hts-concept-subsumes-outcome-subsumed-by = Subsumiert von
hts-concept-subsumes-outcome-not-subsumed = Nicht subsumiert
hts-concept-relations-conflict-caveat = Die Konzeptabfrage meldet diese Hierarchiebeziehung, die Subsumptionsprüfung bestätigt sie jedoch nicht. Meist wurde die Subsumptionshülle nach dem erneuten Import des CodeSystem nicht neu aufgebaut; die Hierarchie selbst blieb erhalten.
hts-concept-relations-empty = Dieses Konzept hat keine über- oder untergeordneten Codes zum Vergleich.
hts-concept-relations-dropped = { $n } weitere Vergleichscodes wurden nicht geprüft; dieses Panel führt höchstens 20 Subsumptionsaufrufe pro Darstellung aus.
hts-concept-relations-compare-label = Mit Code vergleichen
hts-concept-relations-compare-placeholder = Ein anderer Code in diesem System
hts-concept-relations-compare-hint = Das System ist auf das dieses Konzepts festgelegt, geben Sie daher nur den Code ein. Geprüft wird, ob dieser Code das vorliegende subsumiert.
hts-concept-relations-compare-submit = Vergleichen

## HTS-Detailseiten -- kompakte Kopfzeile V3 (#551, Slices B/C/D).
## Gemeinsame Beschriftungen für die Chip-Zeile und die Aufklappbox der
## CodeSystem-/ValueSet-/ConceptMap-Detailseiten sowie die Überschriften
## der Ergebnispanels und die beiden Ehrlichkeitshinweise (Baummodus-Pager,
## originMap im Rückwärtsmodus).

hts-detail-facts-label = Fakten
hts-detail-canonical-url = Kanonische URL
hts-detail-version-label = Version
hts-detail-status-label = Status
hts-cs-detail-facts-summary = Alle CodeSystem-Fakten
hts-vs-detail-facts-summary = Alle ValueSet-Fakten
hts-cm-detail-facts-summary = Alle ConceptMap-Fakten
hts-cs-lookup-definition = Definition
hts-cs-validate-result-heading = Validierungsergebnis
hts-cs-subsumes-result-heading = Subsumtionsergebnis
hts-vs-expand-result-heading = Expansion
hts-vs-expand-table-caption = Vom Terminologieserver zurückgegebene Expansionsmitglieder.
hts-vs-expand-tree-note = Der Baummodus liefert die gesamte Hierarchie; der Pager gibt es nur im flachen Modus.
hts-cm-translate-table-caption = Vom Terminologieserver zurückgegebene Übersetzungstreffer.


# Capability & Conformance page (HTS mirror of HFS's page). The shared
# `cap-*` and `nav-capability-conformance` keys carry everything both
# pages say identically; only what is specific to a terminology server
# lives here.
hts-capability-lede = Was dieser Terminologieserver aktuell anbietet — live aus /metadata zusammengestellt.
hts-capability-operations-empty = Keine Operationen angekündigt.
hts-capability-rest-empty = Keine REST-Ressourcen angekündigt.
hts-capability-terminology-heading = Terminologie-Fähigkeiten
hts-capability-expansion-hierarchical = Hierarchische Expansion
hts-capability-expansion-paging = Expansions-Paging
hts-capability-expansion-incomplete = Unvollständige Expansionen
hts-capability-expansion-parameters = $expand-Parameter
hts-capability-validate-code-translations = Validate-code-Übersetzungen
hts-capability-translation-needs-map = Übersetzung benötigt eine Map
hts-capability-closure = Closure-Pflege
hts-capability-code-systems-declared = Deklarierte Codesysteme
hts-capability-flag-true = Ja
hts-capability-flag-false = Nein

# Home V3 tile sub-lines. The mockup folds Backend, FHIR version,
# Bundled data and Avg latency into the sub-line of the tile each
# qualifies, instead of giving them tiles of their own.
hts-home-tile-status-sub = Backend { $backend } · FHIR { $version }
hts-home-tile-uptime-sub = hts v{ $version } · keine Neustarts seit { $since } UTC
hts-home-tile-uptime-sub-noclock = hts v{ $version }
hts-home-tile-loaded-systems-sub = { $mib } MiB auf der Festplatte gebündelt
hts-home-tile-requests-sub = { $ms } ms Durchschnitt · aus /metrics

# Chart caption, composed from the SELECTED window and status class.
# Each locale owns its own word order through the two placeables.
hts-home-chart-hint = { $window }, { $classes }. Wird erfasst, solange diese Seite geöffnet ist. Ohne den eigenen 15-s-Aktualisierungsabruf dieser Seite und /metrics.
hts-home-chart-hint-window-15m = Letzte 15 Minuten
hts-home-chart-hint-window-1h = Letzte Stunde
hts-home-chart-hint-window-6h = Letzte 6 Stunden
hts-home-chart-hint-series-all = alle Statusklassen
hts-home-chart-hint-series-2xx = nur 2xx-Antworten
hts-home-chart-hint-series-4xx = nur 4xx-Antworten
hts-home-chart-hint-series-5xx = nur 5xx-Antworten

## Nur-Bearer-Authentifizierung (#1560): Auth aktiv, keine Browser-Anmeldung konfiguriert
auth-bearer-only = Die Authentifizierung ist auf diesem Server aktiviert, aber keine Browser-Anmeldung ist konfiguriert. Seiten, die die FHIR-API aus dem Browser aufrufen — Ressourcen, Batch / Transaction, gespeicherte Abfragen und Einstellungen — werden mit 401 abgewiesen. Setzen Sie HFS_UI_LOGIN_CLIENT_ID, um die Anmeldung zu aktivieren, oder verwenden Sie die API direkt mit einem Bearer-Token.
auth-admin-scope = Diese Seite verwaltet Mandanten und Massenimport-Übermittlungen für den gesamten Server. Ihre Anmeldung enthält keinen System-Scope mit der nötigen Berechtigung (system/*.r zum Anzeigen, system/*.c zum Anlegen, system/*.d zum Löschen), daher wurde die Anfrage abgelehnt.
auth-admin-tenant-bound = Diese Seite verwaltet Mandanten und Massenimport-Übermittlungen für den gesamten Server. Ihre Anmeldung ist an einen Mandanten gebunden und kann den Server daher unabhängig von ihren Scopes nicht verwalten. Melden Sie sich mit einem Systemkonto ohne Mandanten-Claim an.
auth-unverified-session = Dieser Server konnte das Zugriffstoken Ihrer Anmeldung nicht verifizieren und kann daher nicht feststellen, welchen Mandanten Sie sehen dürfen; diese Seite wurde abgelehnt. Melden Sie sich ab und erneut an; tritt das weiterhin auf, bitten Sie die Administration, die Token-Validierung des Servers zu prüfen (Aussteller, Zielgruppe und Signaturschlüssel).
auth-login-unavailable = Anmeldung fehlgeschlagen: Dieser Server konnte die Anmeldung nicht abschließen. Das Problem liegt beim Server, nicht bei Ihrer Anfrage. Versuchen Sie es gleich noch einmal; tritt das weiterhin auf, bitten Sie die Administration, das Serverprotokoll zu prüfen.
auth-tenant-claim-refused = Ihre Anmeldung ist verifiziert, aber der im Zugriffstoken genannte Mandant kann von diesem Server nicht bedient werden (der Claim ist fehlerhaft oder nennt einen für interne Zwecke reservierten Mandanten); diese Seite wurde daher abgelehnt. Bitten Sie die Administration, den Mandanten-Claim zu prüfen, den Ihr Identitätsanbieter für Ihr Konto ausstellt.
batch-sign-in-required = Dieser Server hat keine Browser-Anmeldung konfiguriert, daher kann diese Seite die Anfrage nicht authentifizieren. Setzen Sie HFS_UI_LOGIN_CLIENT_ID, um Bundles von hier auszuführen.
batch-too-large = Das Bundle ist größer, als dieser Server annimmt. Teilen Sie es in kleinere Bundles auf oder erhöhen Sie HFS_MAX_BODY_SIZE auf dem Server.
batch-connection-dropped = Die Verbindung wurde geschlossen, bevor der Server geantwortet hat. Falls Ihre Sitzung abgelaufen ist, melden Sie sich erneut an; das Bundle kann auch größer sein, als dieser Server annimmt.

# SQL Library selection and unavailable collection states (#1884).
sql-library-select-title = Abfrage oder Ansicht auswählen
sql-library-select-lede = Wähle einen Eintrag aus der Liste oder erstelle einen neuen.
sql-library-unavailable-title = Die Auswahl ist nicht verfügbar
sql-library-unavailable-lede = Die verfügbaren Abfragen und Ansichten konnten nicht überprüft werden.
