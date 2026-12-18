![murmur](docs/assets/murmur-banner.png)

![Rust](https://img.shields.io/badge/rust-1.85%2B-orange)
![Kotlin](https://img.shields.io/badge/kotlin-2.4-blue)
[![License](https://img.shields.io/badge/license-MIT-green)](LICENSE)

**Device continuity для Android и Linux — encrypted, self-hosted и blazingly fast, written in Rust 🦀.**

murmur связывает телефон и ноутбуки в одну зашифрованную семью: общий буфер
обмена, двусторонние уведомления с ответами, Android в роли MPRIS2-плеера
на системной шине Linux и живое зеркало экрана телефона с управлением — клик
на ноутбуке становится тапом по телефону. Трафик идёт через ваш zero-knowledge
relay или напрямую по LAN — вообще без сервера.

XChaCha20-Poly1305, пейринг через ephemeral X25519 с проверкой SAS, freedesktop
notifications, MPRIS2, systemd user units и failover на уровне протокола — всё
это собрано так, чтобы не разваливаться на нестабильных сетях. Проект активно
развивается: новые возможности добавляются постоянно. Android-клиент при этом —
не страшный служебный агент, а очень красивое и удобное приложение для
ежедневного использования.

## Быстрый старт

Всё ставится из релизных бинарей — тулчейны не нужны.

> **Serverless?** Если все устройства живут в одной LAN, первый шаг не нужен —
> начинайте сразу с ноутбука.

1. **Relay — необязателен.** Нужен только для связи вне одной LAN:

   ```shell
   curl -fsSL https://raw.githubusercontent.com/koloideal/murmur/main/install-server.sh | sudo sh
   ```

   Направьте TLS reverse proxy на `127.0.0.1:8770`.

2. **Ноутбук** — под вашим обычным пользователем, без root:

   ```shell
   curl -fsSL https://raw.githubusercontent.com/koloideal/murmur/main/install-client.sh | sh
   ```

   Инсталлер интерактивно проведёт пейринг. Затем:

   ```shell
   murmurctl doctor   # пейринг сам ставит и запускает демона
   ```

3. **Телефон** — скачайте `murmur-android.apk` из
   [Releases](https://github.com/koloideal/murmur/releases) на ноутбук,
   подключите телефон с включённой USB-отладкой и поставьте через adb (см.
   предупреждение ниже — тапа по APK недостаточно). Затем выполните
   `murmurctl invite` на ноутбуке и отсканируйте QR. Визуальный гайд по
   пейрингу: [docs/pairing.md](docs/pairing.md).

> [!WARNING]
> **Приложение на телефон ставится только через `adb install` — не тапом по
> APK.** murmur запрашивает тяжёлые гранты, а доступ к уведомлениям — одно из
> restricted-разрешений Android: подпись у APK наша, не магазинная, поэтому
> установленное тапом приложение считается недоверенным sideload'ом, и выдача
> разрешения прячется за «restricted settings». Установка через adb это
> ограничение снимает:
>
> ```sh
> adb install murmur-android.apk    # обновление: adb install -r murmur-android.apk
> ```

Обновление — это повторный запуск того же инсталлера.

> **Фаервол:** ноутбуку нужны UDP `17893` для обнаружения и TCP
> `17894`/`17895` для соединений и пейринга — nftables/ufw с `policy drop`
> молча их съедает. См. [docs/murmurd.md](docs/murmurd.md#firewall).

murmur не эмулирует десктопные интерфейсы, а использует их напрямую:
freedesktop notifications для уведомлений, MPRIS2 для медиа, selection events
для буфера обмена и systemd user units для запуска демона. Поэтому медиаклавиши,
`playerctl`, waybar и swaync не отличают телефон от локального плеера. Поверх
этого есть waybar island — живой индикатор связи и floating player рядом с баром.

Сетевая модель тоже не строится вокруг одного пути. Прямые LAN links и relay
работают одновременно, дубликаты и echo отфильтровываются протоколом, а разрывы
Wi-Fi или смена адреса не требуют ручного переподключения.

## Документация

| Хочу… | Куда смотреть |
|---|---|
| Быстро поставить и спарить телефон | [Пейринг телефона — визуальный гайд](docs/pairing.md) |
| Понять, как это работает внутри | [Архитектура](docs/architecture.md) |
| Посмотреть полный дизайн | [Дизайн-док](DESIGN.md) |
| Поднять и администрировать relay | [murmurs — relay](docs/murmurs.md) |
| Настроить ноутбук, файрвол или установку без интерактива | [murmurd — демон ноутбука](docs/murmurd.md) |
| Управлять демоном, устройствами и пейрингом | [murmurctl — CLI](docs/murmurctl.md) |
| Поставить waybar island | [murmurt — island](docs/murmurt.md) |
| Понять приложение на телефоне, его гранты и установку через adb | [Android-приложение](docs/android.md) |
| Зеркалить экран телефона и управлять им с ноутбука | [Зеркало экрана](docs/screen.md) |
| Перейти в английскую версию README | [README.md](README.md) |

## Где работает

* **wlroots-композиторы и KDE Plasma** — полная поддержка буфера обмена и
  presence. В GNOME нужных протоколов нет: clipboard и idle detection будут
  недоступны, остальное работает. `murmurctl doctor` точно покажет, что умеет
  ваша сессия.
* **Waybar island — Hyprland-first.** Сами waybar/swaync портируемы, но
  позиционирование popup и hover-хоткеи говорят через `hyprctl`.
* **VPN на телефоне может сломать связность в LAN.** Исключите murmur в
  per-app настройках VPN-приложения, иначе пейринг и LAN fast path уйдут через relay.
* **Обнаружение в LAN работает через IPv4 broadcast.** Для пиров из другого
  VLAN используйте `murmurctl dial <ip>` или relay.
* **Live-only.** Нет офлайн-очередей и истории: фрейм доставляется сейчас или
  никогда. Полезная нагрузка ограничена 4 МиБ.

## Сравнение с альтернативами

| Если вам нужно… | Лучший выбор |
|---|---|
| Максимум функций в одной LAN: SMS, файлы, remote input, команды | KDE Connect / GSConnect |
| Android + Linux вне одной LAN, без чужого облака | murmur |
| Zero-knowledge relay под своим контролем | murmur |
| Чистая serverless LAN-семья | murmur или KDE Connect |
| Apple-only continuity | Apple Continuity |
| Android + Windows | Microsoft Phone Link |

murmur не конкурирует с KDE Connect по количеству галочек. Это более узкий
инструмент: общий clipboard, двусторонние уведомления, нативное медиа и живой
encrypted transport между Android и Linux. Зато внутри этого контура он делает
то, чего не делают LAN-only решения: продолжает работать после выхода из одной
подсети и не требует доверия к посреднику.

---

MIT 2025-2026 | made by [kolo](https://t.me/kolo_id)
