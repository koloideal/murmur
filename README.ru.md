# murmur

![Rust](https://img.shields.io/badge/rust-1.85%2B-orange)
![Kotlin](https://img.shields.io/badge/kotlin-2.1-blue)
[![License](https://img.shields.io/badge/license-MIT-green)](LICENSE)

Device continuity между Android-телефоном и Linux-ноутбуками.

📚 [Документация](docs/) · [Дизайн-док](DESIGN.md) · 🌍 [README EN](README.md)

### Назначение

murmur делает ваш телефон и ноутбуки одной **зашифрованной семьёй**. Уведомления,
на которые можно ответить с десктопа, один общий буфер обмена, телефон как
нативный системный медиаплеер — со сквозным шифрованием через zero-knowledge
релей, который вы хостите сами, или через чистую LAN-семью вообще без сервера.

Если вы устали от KDE Connect, который умирает, как только устройства покидают
одну LAN, от Apple Continuity, требующего железо Apple с обоих концов — вы не
одни, и murmur это решение. Релей, на который вы его направите, не может
прочесть ни байта из того, что через него проходит; а для LAN-семьи не нужен
даже он. Не каждому проекту нужен слой device-continuity, но взгляните, что
предлагает murmur.

#### Ключевые возможности:

* **Уведомления в обе стороны**. Попапы телефона появляются на ноутбуке как
  нативные freedesktop-уведомления с inline-ответами; закрытие где угодно —
  включая сам телефон — закрывает везде.
* **Телефон — настоящий медиаплеер**. `org.mpris.MediaPlayer2` на системной
  шине: медиаклавиши, `playerctl`, виджеты waybar/swaync работают без
  модификаций.
* **Один буфер обмена**. Настоящие события выделения, не поллинг; текст, URI,
  изображения. Парольные клипы с меткой KeePassXC не покидают машину.
* **Остров в waybar**. Статус синхронизации, направление буфера и плавающий
  плеер-попап, позиционирующийся по accessibility-дереву бара.
* **Zero-knowledge транспорт**. XChaCha20-Poly1305 ключом семьи, который релей
  никогда не видит; пэйринг верифицируется шестизначным SAS против MITM.
* **Serverless-вариант**. Чистая LAN-семья: UDP-биконы, прямой TCP, ничто не
  покидает подсеть.
* **Failover по дизайну**. Прямые LAN-линки соревнуются с релейной копией
  каждого фрейма; multi-hop mesh перезванивается через мигание Wi-Fi, смену
  DHCP и смерть транзитных узлов.

Машинерия корректности за всем этим — в [docs/architecture.md](docs/architecture.md).

### Быстрый старт

Всё ставится из релизных бинарей — тулчейны не нужны.

1. **Релей** — любая ваша Linux-машина (или пропустите совсем для serverless LAN-семьи):

```shell
curl -fsSL https://raw.githubusercontent.com/koloideal/murmur/main/install-server.sh | sudo sh
# ==> bootstrap code: T45K-TP6D   — одноразовый, пока семья пуста
```

Направьте TLS reverse proxy на `127.0.0.1:8770`.

2. **Ноутбук** — ваш пользователь, без рута:

```shell
curl -fsSL https://raw.githubusercontent.com/koloideal/murmur/main/install-client.sh | sh
```

Инсталлер интерактивно проведёт пэйринг. Затем:

```shell
systemctl --user start murmurd && murmurd doctor
```

3. **Телефон** — возьмите `murmur-android.apk` из
[Releases](https://github.com/koloideal/murmur/releases) (совместимо с Obtainium),
выполните `murmurctl invite` на ноутбуке, отсканируйте QR —
визуальный гайд: [docs/pairing.md](docs/pairing.md).

Обновление — это повторный запуск того же инсталлера.

> **Фаерволы:** ноутбуку нужны UDP `17893` (биконы) и TCP `17894`/`17895`
> (линки, пэйринг) для LAN fast path — nftables/ufw с `policy drop` молча их
> съедает. См. [docs/murmurd.md](docs/murmurd.md#firewall).

### Где работает

* **Любой wlroots-композитор или KDE Plasma** — полная поддержка буфера и
  presence. В GNOME нет ни одного протокола: буфер и idle-детект молчат, всё
  остальное работает. `murmurd doctor` точно скажет, что exposes ваша сессия.
* **Остров — Hyprland-first** — waybar/swaync портируемы, но позиционирование
  попапа и hover-хоткеи говорят на `hyprctl`.
* **VPN на телефоне ломает LAN-доступность** — исключите murmur в per-app
  настройках VPN-приложения, иначе пэйринг и fast path уйдут в релей.
* **LAN-discovery — только IPv4 broadcast** — кросс-VLAN пиры требуют
  `murmurctl dial <ip>` или релей.
* **Live-only, ограниченно** — никаких офлайн-очередей и истории: фрейм
  доставляется сейчас или никогда. Пейлоады ограничены 4 МиБ.

---

MIT 2025-2026 | made by [kolo](https://t.me/kolo_id)
