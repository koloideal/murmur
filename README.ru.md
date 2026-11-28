# murmur

**Device continuity между Android-телефоном и Linux-ноутбуками:**
уведомления, на которые можно ответить с десктопа, один общий буфер
обмена, телефон как нативный системный медиаплеер — со сквозным
шифрованием через zero-knowledge релей, который вы хостите сами,
или через чистую LAN-семью вообще без сервера.

📖 [Дизайн-док](DESIGN.md) · [Документация](docs/) · 🌍 [README EN](README.md)

![плеер-попап murmur — телефон как нативный системный плеер](docs/assets/player-popup.png)

![Rust](https://img.shields.io/badge/rust-1.85%2B-orange)
![Kotlin](https://img.shields.io/badge/kotlin-2.1-blue)
[![License](https://img.shields.io/badge/license-MIT-green)](LICENSE)

## Возможности

- **Уведомления в обе стороны** — попапы телефона появляются на ноутбуке
  как нативные freedesktop-уведомления с inline-ответами; закрытие где
  угодно (включая сам телефон) закрывает везде.
- **Телефон — настоящий медиаплеер** — `org.mpris.MediaPlayer2` на
  системной шине: медиаклавиши, `playerctl`, виджеты waybar/swaync
  работают без модификаций.
- **Один буфер обмена** — настоящие события выделения, не поллинг;
  текст, URI, изображения. Парольные клипы с меткой KeePassXC не
  покидают машину.
- **Остров в waybar** — статус синхронизации, направление буфера и
  плавающий плеер-попап, позиционирующийся по accessibility-дереву бара.
- **Zero-knowledge транспорт** — XChaCha20-Poly1305 ключом семьи,
  который релей никогда не видит; пэйринг верифицируется шестизначным
  SAS против MITM.
- **Serverless-вариант** — чистая LAN-семья: UDP-биконы, прямой TCP,
  ничто не покидает подсеть.
- **Failover по дизайну** — прямые LAN-линки соревнуются с релейной
  копией каждого фрейма; multi-hop mesh перезванивается через мигание
  Wi-Fi, смену DHCP и смерть транзитных узлов.

## Быстрый старт

Всё ставится из релизных бинарей — тулчейны не нужны.

**1. Релей** (любая ваша Linux-машина):

```console
$ curl -fsSL https://raw.githubusercontent.com/koloideal/murmur/main/install-server.sh | sudo sh
==> bootstrap code: T45K-TP6D      # одноразовый, пока семья пуста
```

Направьте TLS reverse proxy на `127.0.0.1:8770` — или пропустите
релей совсем для serverless LAN-семьи.

**2. Ноутбук** (ваш пользователь, без рута):

```console
$ curl -fsSL https://raw.githubusercontent.com/koloideal/murmur/main/install-client.sh | sh
```

Инсталлер интерактивно проведёт пэйринг. Затем:

```console
$ systemctl --user start murmurd && murmurd doctor
```

**3. Телефон:** возьмите `murmur-android.apk` из
[Releases](https://github.com/koloideal/murmur/releases)
(совместимо с Obtainium), выполните `murmurctl invite` на ноутбуке,
отсканируйте QR.

Обновление — это повторный запуск того же инсталлера. Детали,
неинтерактивные флаги и доки по каждому бинарю: [docs/](docs/).

> **Фаерволы:** ноутбуку нужны UDP `17893` (биконы) и TCP
> `17894`/`17895` (линки, пэйринг) для LAN fast path — nftables/ufw
> с `policy drop` молча их съедает. См.
> [docs/murmurd.md](docs/murmurd.md#firewall).

## Где работает

- **Любой wlroots-композитор или KDE Plasma** — полная поддержка
  буфера и presence (`ext-data-control-v1`, `ext-idle-notify-v1`).
  В GNOME их нет: буфер и idle-детект молчат, всё остальное работает.
  `murmurd doctor` точно скажет, что exposes ваша сессия.
- **Остров — Hyprland-first** — waybar/swaync портируемы, но
  позиционирование попапа и hover-хоткеи говорят на `hyprctl`.
- **VPN на телефоне ломает LAN-доступность** — исключите murmur в
  per-app настройках VPN-приложения, иначе пэйринг и fast path уйдут
  в релей.
- **LAN-discovery — только IPv4 broadcast** — кросс-VLAN пиры требуют
  `murmurctl dial <ip>` или релей.
- **Live-only, ограниченно** — никаких офлайн-очередей и истории:
  фрейм доставляется сейчас или никогда. Пейлоады ограничены 4 МиБ.

## Почему не KDE Connect / Apple Continuity / Tailscale

KDE Connect нужна общая LAN. Continuity нужно железо Apple с обоих
концов. Tailscale нужен их координатор. murmur не нужен никто — сервер,
который у вас уже есть и который не может прочесть ни байта из того,
что через него проходит; а для LAN-семьи не нужен даже он.

## Документация

| | |
|---|---|
| [docs/architecture.md](docs/architecture.md) | threat model, элекшн, дедуп, anti-echo — вся машинерия корректности |
| [docs/murmurd.md](docs/murmurd.md) | демон: команды, конфиг, фаервол, протоколы сессии |
| [docs/murmurctl.md](docs/murmurctl.md) | справка CLI + коды выхода |
| [docs/murmurt.md](docs/murmurt.md) | установщик острова, матрица композиторов |
| [docs/murmurs.md](docs/murmurs.md) | эксплуатация релея, admin socket, bootstrap |
| [DESIGN.md](DESIGN.md) | полная спецификация протокола |

## Устройство репозитория

| Пакет | Стек | Роль |
|---|---|---|
| `server/` | Rust | `murmurs` — тупой live-only релей, статический musl-бинарь |
| `laptop/` | Rust workspace | `murmurd` + `murmurctl` + `murmurt` |
| `mobile/` | Kotlin | Android-агент |
| `shared/` | Rust | `murmur-proto` — конверт, крипто, wire-типы |

---

MIT 2025-2026 | made by [kolo](https://t.me/kolo_id)
