# Dashboard + Notch: spec

Amaç: tek bakışta hangi agent'ın hangi mission/task üzerinde ne durumda çalıştığını, token harcamasını, Ollaya kararlarını ve workflow'ları görmek; onay bekleyeni notch'tan kabul/red etmek, çalışanı durdurmak.

Seçilen yön (mockup v3): notch B (hiyerarşik liste) + dashboard (sol ağaç, üstte kanban, altta pipeline). Gantt yok.

## Notch paneli
- Kapalı: notch'un iki yanında hap. Sol: nabız noktası + "N aktif". Sağ: bugünkü token + onay rozeti.
- Açık (hover): proje → mission → run satırları. Satır: agent chip, süre, canlı token, `Durdur` veya `Kabul`/`Reddet`. Altta Night Ministry durumu + "Dashboard'u aç".
- Satıra tıklama dashboard'u o mission'da açar. Butonlar satır tıklamasını tetiklemez.
- Panel/geometri: `DynamicNotchKit` (MIT, SPM; `NSScreen.notchSize`, notch'suz ekranda sahte notch). Kendi NSPanel kodu yazılmaz. Referans: `personal/caroline/pipeline/docs/notch/research.md` §3-4. boring.notch (GPL-3) kodu kopyalanmaz.
- Panel odağı çalmaz (non-activating), uygulama zaten menü çubuğu-only (LSUIElement).

## Dashboard
- Üst KPI: aktif agent n/9, bugünkü token (bilinen / tahmini ayrı), tahmini $, onay bekleyen, Night Ministry.
- Sol ağaç: proje → mission → task → run; durum ikonları; proje seçimi kanban'ı filtreler.
- Kanban sütunları: Yeni/Sınıflandırıldı · Planlandı · Çalışıyor · Doğrulanıyor · Onay bekliyor · Arşiv/Başarısız.
- Pipeline (seçili mission): Intent → Ollaya sınıflandırma (bucket/risk/mutates + güven) → Routing (aday tablosu, seçilen, why) → Run (branch, token kırılımı) → Doğrulama → Kabul. Decompose edilmişse alt task akışı.
- Sekmeler: Pano · Agentlar · Token · Ollaya · Workflow'lar. İlk sürümde Pano yeni; diğerleri mevcut ekranları (`Agents`, `Routing`, `Night`, workflow listesi) yeniden kullanır.

## Veri
Mevcut: `/missions/{id}` zaten `tasks`, `runs` ve `events[].fingerprint` (Ollaya sınıflandırması + güven) döndürüyor; `/routing` aday tablosu; `/workflows`; `/agents`.
Eksik, daemon'a eklenecek:
- `GET /tree`: proje → mission → task → run ağacı, her düğümde durum, agent, süre, normalize token. Tek çağrı.
- `GET /tokens`: bugünkü toplam; proje başına, agent başına; `known` ve `estimated_unknown` ayrı (bilinmeyen kullanım hiçbir zaman 0 sayılmaz; ders: usage/2).
Uygulama bunlarla mevcut 16 çağrılık yoklamayı azaltır; yoklama 5 sn kalır, çalışan run varken 2 sn.

## Boyut/konum doğrulaması (kabul ölçütü)
- Hiçbir metin 11pt'nin altında değil; zoom/scale ile küçültme yok.
- `--snapshot` ile ImageRenderer render'ı (ScrollView'suz, `scroll: false`) şu senaryolarda: boş veri, çok uzun başlık/agent id, 50 mission, onay bekleyen satır, token bilinmiyor.
- Her render için ölçüm: kırpılma, satır kırılması (chip/buton), kardeş çakışması. Ölçüm başarısızsa test kırmızı.
- Notch'ta kapalı/açık hâl, notch'lu ve notch'suz ekran.

## Yapılmayacak
Medya/takvim/shelf, drop hedefi, niyet girişi notch'ta (niyet dashboard'da kalır), Gantt, Share Extension.

## Sıra (her biri ayrı intent, `intentocracy run` ile)
1. `/tree` + `/tokens` + pytest.
2. Store/API tarafı (`Store.swift`) yeni uçlara geçiş.
3. Dashboard Pano: ağaç + kanban + pipeline + snapshot ölçümleri.
4. Notch paneli (DynamicNotchKit) + snapshot ölçümleri.
5. Diğer sekmeler.
