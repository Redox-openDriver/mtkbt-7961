# mtkbt-7961

Bluetooth ноутбука Lenovo ThinkBook 16 G6 ABP (тип 21KK) для Redox OS, с проверкой на Linux: адаптер MediaTek MT7961
по USB (0489:e0cd). Драйвер — мост: он включает адаптер (загружает прошивку служебными командами MediaTek), а дальше
передаёт пакеты HCI библиотеке [vinculum](https://github.com/Redox-openDriver/vinculum), которая ведёт соединения,
сопряжение и звук. Звук идёт в лучшем кодеке, который понимают обе стороны: в наушники — LDAC, AAC или SBC, с
телефона — AAC или SBC.

Как адаптер устроен и что он ждёт от хоста — в [PROTOCOL.md](PROTOCOL.md).

## Что готово
| часть | что делает |
|---|---|
| `core` | без `std`: разбор файла прошивки, команды и ответы WMT, запросы USB к регистрам, включение адаптера как в Linux (секции, которые уже в чипе, пропускаются), выключение; симулятор чипа для проверок |
| `linux` | `mtkbt-dev` ничего не отправляет адаптеру: `firmware` — устройство файла прошивки, `plan` — что драйвер отправит при включении (прогон на симуляторе с настоящим файлом), `usb` — раскладка USB из sysfs и та ли она, `decode` — запись `btmon -w` словами (ключи скрыты) |
| `redox` | демон `mtkbtd` для `xhcid`: включает адаптер, читает события и ACL в своих потоках и даёт схему `bluetooth`: `status`, `control` (сопряжение, поиск, подключение, воспроизведение, пауза, громкость, кнопки телефона, подтверждение, забыть), `audio` — PCM для наушников так же, как для `audiod` (16 бит, стерео, 44,1 кГц; частота потока подгоняется, отдаётся в такт по таймеру). Звук от телефона раскодируется и идёт в `audiod` через `/scheme/audio`, то есть в динамики ноутбука. Мыши Bluetooth LE: поиск, сопряжение, движение, кнопки и оба колеса в `inputd`, заряд в `status`, а сопряжённая мышь подключается сама, как только её включат. Собран и проверен clippy под Redox, на железе ещё не запускался |

Ключи сопряжения лежат у демона в файлах с правами 0600: классический Bluetooth — `/etc/mtkbt/keys` (`MTKBT_KEYS`),
LE — `/etc/mtkbt/le` (`MTKBT_BONDS`) вместе с раскладкой HID, чтобы мышь после включения работала без долгого опроса.
Для сопряжения LE нужны случайные числа из `/scheme/rand`.
Прошивку для Redox нужно положить несжатой в `/usr/lib/firmware/mediatek/` (`MTKBT_FIRMWARE`), а строку для `xhcid` —
из `redox/xhcid.d/mtkbt.toml` в `/etc/xhcid.d/`.

## Чего пока нет
- Голоса (HFP): в `xhcid` нет изохронных передач.
- Клавиатур по Bluetooth LE и боковых кнопок мыши: в `inputd` у мыши только три кнопки.
- Вывода `audiod` в наушники: `audiod` пишет только в `/scheme/audiohw`, поэтому программы, которым нужны наушники, пишут в `/scheme/bluetooth/audio` (тот же формат, что у `/scheme/audio`).
- Проверки на железе: в Linux адаптер занят `btusb`, а сброс адаптера рвёт работающие подключения.

## Мышь по Bluetooth LE в Redox
```sh
echo "le-search on" > /scheme/bluetooth/control
cat /scheme/bluetooth/status
echo "le-connect AA:BB:CC:DD:EE:FF/random" > /scheme/bluetooth/control
echo "le-forget AA:BB:CC:DD:EE:FF/random" > /scheme/bluetooth/control
```
Перед поиском мышь переводят в режим сопряжения (у Logitech — долгое нажатие кнопки Easy-Switch). Найденные
устройства пишутся в журнал демона вместе с готовой командой подключения.

## Попробовать
```sh
cargo build --release
target/release/mtkbt-dev firmware
target/release/mtkbt-dev plan --redox
target/release/mtkbt-dev usb
sudo btmon -w /tmp/bt.btsnoop
target/release/mtkbt-dev decode /tmp/bt.btsnoop
```

## Лицензия

[GNU AGPL-3.0-or-later](LICENSE), © 2026 AristarkhKenebas.

Код написан с помощью ИИ-ассистента под руководством автора, поэтому в upstream Redox OS не отправляется: Redox не
принимает код, созданный языковыми моделями.
