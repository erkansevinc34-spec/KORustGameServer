# Hibrit Car — Sınıf Oynanış Kılavuzu (USKO 83, klasik)

Kaynaklar: knightonlinerehber.net (warrior / rogue / mage / priest / kurian rehberleri),
knightforum.com/siniflar/*, ucuzagb.com stat dağılımı.

Bu dosya bot AI davranışı için referanstır. Stat/skill dağılımları DB'de uygulanmıştır
(userdata: strong/sta/dex/intel/cha; skill5=cat1, skill6=cat2, skill7=cat3, skill8=master).

## Ortak kurallar
- 1v1 akışı: önce debuff/CC, sonra burst; kaçan hedefi yavaşlat/kilitle.
- Savaş öncesi buff, HP düşükken kaçış/AC buff, pot yönetimi (sunucuda pot handler'ı yok).
- Skill kullanımı sıralı ve cooldown'a bağlı; rastgele skill spam yok.

## Warrior — 106 Guardian (STR 255 / HP 177)
- Rol: ön saf tank + tek hedef burst + alan (Berserker Echo).
- Build: Attack 80 / Defense 55 / Master 13.
- Ana skiller: Hell Blade (80: %300+350), Howling Sword (70: %300+200),
  Blooding (75: %200+150 + 20sn 1000 DoT), Sword Dancing (60: %250+150),
  Thrust (55: %200), Cleave (45: %250), Sword Aura (57: %200+100).
- Defense: Hinder/Arrest/Bulwark/Evading/Iron Skin (kalkan takılıysa tam AC),
  Wall of Iron (75: 10sn AC x3), Provoke, Descent, Sacrifice.
- Oynanış: Descent ile hedefe atla → Provoke → Wall of Iron → Hell Blade + Howling Sword.
- Zayıf: menzil; mage/okçuyu Sprint olmadan yakalayamaz.
- Bot kuralı: 2m'de R-attack; Hell Blade/Howling Sword cooldown'da; HP<40% → Wall of Iron.

## Rogue — 108 Penetrator (DEX 255 / HP 177)
- Rol: burst suikastçı; en yüksek hareket hızı, düşük HP, kalkan yok.
- Build: Assassinate 80 / Search (Explore) 55 / Master 13.
- Combo: Stealth (45) ile yaklaş → Critical Point (80) → Spike (55: %600) →
  Stab2 (%250+50) → Thrust → Pierce; kaçan hedefe Swift / Light Feet.
- Zayıf: kalabalıkta kırılgan; warrior tek vuruşu tehlikeli.
- Bot kuralı: hedefe 1.5m'ye yaklaş; Spike hazır olunca açılış; hedef HP<%30 → Spike/Stab2 bitir;
  kendi HP<%35 → geri çekil (Swift).

## Mage — 110 Necromancer (INT 160 / MP 255 / HP 57)
- Rol: alan hasarı + yavaşlatma/CC; en kırılgan sınıf (paper mage).
- Build: Fire 80 / Ice 45 / Master 23.
- Fire: Supernova (60: 1800 + 600 DoT), Meteor Fall (70: 2100 AoE),
  Incineration (70: 2500), Igzination (80: 3000), Vampiric Fire (can çalma).
- Ice: Cold Wave (%65 yavaşlatma), Frost Nova (60: 1260 AoE + %30 hız 20sn),
  Blizzard (45: 353 AoE), Ice Storm (70: 1470 AoE + yavaşlatma),
  Ice Barrier / Frozen Armor (AC +180).
- Oynanış: 8–15m mesafe koru; önce yavaşlat (Frost Nova/Blizzard), sonra Fire burst;
  melee yaklaşınca Ice slow + Blink/Teleport kaçış (Blink 20m).
- Bot kuralı: 10–12m'de kal; hedef yaklaşınca Ice slow + geri kaç; cooldown'da Fire; HP<%50 → Ice Barrier + kaç.

## Priest — 112 Darkpriest (STR 112 / INT 194 / HP 176)
- Rol: destek — heal + Aura buff + Spirit debuff.
- Build: Heal 60 / Spirit 75 / Master 13.
- Heal: Great Healing 720, Massive 960, Superior Healing 1920, Complete Healing 10.000,
  Group Complete 10.000 (60), Past Recovery (75).
- Spirit: Torment, Malice, Parasite, Superioris, Massive (savunma/HP düşürme).
- Buff: Prayer of God's Power (+%50 AP, 100sn), Prayer of Cronos (+%20 AP).
- Oynanış: savaş öncesi Prayer of God's Power; Torment/Parasite ile hedefi zayıflat;
  düşen dostu Complete Heal; Cure Curse / Cure Disease.
- Bot kuralı: 1v1'de önce debuff → kendini Heal ile yüksek tut → mace ile vur; dost düşükse heal.

## Kurian — 115 (STR 255 / MP 93 / HP 134)
- Rol: hibrit savaşçı — kontrol (Rush/Pull), zırh kırma (Divide Armor), zehir (Devil).
- Build: Attack 80 / Devil 55 / Master 13.
- Attack: Rush (6: 15m atılma), Pull (70: 10m çekme), Smash/QuickSmash/PowerSmash/CriticalSmash
  (ek hasar buff), Critical Bleeding (75: %300+200), Slice Cutting (60: %250),
  Flyer / Blow / Critical Thunder (AoE).
- Devil: Devil Transformation (10: 10dk, heal x2, hasar azaltma + DoT).
- Defense: Divide Armor (zırh kırma), Crouch (80: AC +%100, stat +50, AP -%30).
- Oynanış: Rush ile gir → Divide Armor → Smash buff → Critical Bleeding → kaçanı Pull ile çek.
- Bot kuralı: 5m içindeyse Rush; hedef kaçıyorsa Pull; SP varsa Smash; HP<%50 → Devil.

## Bot AI için sıradaki iş
- Şu an botlar sadece R-attack atıyor (skill paketi göndermiyor).
- Skill kullanımı için: WIZ_MAGIC_PROCESS akışı (cast → effecting), skill id/level tablosu,
  SP/MP tüketimi, cooldown takibi; her sınıf için yukarıdaki sıra deterministik kural olarak yazılacak.
- LLM sadece hedef seçimi / pozisyon / strateji kararında kullanılacak; paket üretimi sunucu-doğrulamalı.
