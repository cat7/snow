# The Quadra 840AV: sound, video and telephone

The Quadra 840AV was Apple's audio-visual Mac: it records sound, takes in video, and its AT&T DSP3210 signal processor
works as a modem and a telephone through Apple's GeoPort Telecom Adapter. Snow emulates all of these. This guide
shows how to use them.

To start the Quadra 840AV, load its ROM as described in [Starting a system](../manual/starting.md).

<div class="warning">
Everything in this guide has only been tested with Mac OS 8.1. Other Mac OS versions may work, but haven't been
tried.
</div>

## Sound input

The Mac records from your computer's default sound input, usually its microphone.

1. Tick **Machine → Sound input from host microphone**. The first time, your operating system may ask whether Snow
   may use the microphone. Allow it.
2. On the Mac, choose the built-in sound input in the Sound control panel (Monitors & Sound in later Mac OS
   versions). Record with any program that records sound, for example SimpleSound, or add an alert sound in the
   Sound control panel.

With the option off, the Mac records silence. While the Mac records, Snow runs at real speed, whatever the speed
setting, so the recording keeps its pitch.

## Video input

The 840AV's video input shows a picture in a window on the Mac's screen, and can capture stills and movies. Choose
the picture under **Machine → Video input**:

- **None**: nothing is plugged in. The Mac finds no signal.
- **Colour bars**: a test picture, colour bars with a white block moving across.
- **Camera**: your computer's camera. It's only listed when Snow finds one. Your operating system may ask whether
  Snow may use the camera. The camera only runs while the Mac shows or captures video.

On the Mac, open Apple Video Player to see the picture.

## Built-in Ethernet

The 840AV has Ethernet on its logic board, an AMD MACE chip, which Snow emulates. It's in the menu as
**Devices → Built-in Ethernet**, with the link choices described in [Ethernet](../manual/network/ethernet.md).

## GeoPort: modem and telephone

The Quadra 840AV's modem port takes Apple's GeoPort Telecom Adapter: a small pod that connects the Mac to a phone line,
while the Mac's DSP does the modem's work. Snow emulates the adapter and gives it a phone line. Snows call each other on
it: on the same computer, or across a network or the internet. On that line you can use a terminal program to connect
two Macs by modem, or make phone calls with Apple Phone, through your computer's microphone and speakers.

### What you need

- A Quadra 840AV in Snow, with Mac OS and Apple's GeoPort software installed: the GeoPort Telecom Adapter extension
  and the Express Modem control panel. For phone calls you also need Apple Telecom 3.0 with Apple Phone.
  The Apple Telecom 3.0 we used wouldn't install at all until a 68k version of the GeoPort Extension was in place;
  we used version 3.0.3 (Telecom Software v3.0.3).
- A program to use the modem with, for example ZTerm, or any other program that works with the modem port.
- For calls between computers: an IPv4 network between them. For calls over the internet, a router that forwards a
  UDP port to the computer that takes the calls (see below).

### Connecting the adapter

1. Start the Quadra 840AV.
2. Tick **Ports → Channel A (modem) → GeoPort Telecom Adapter**.
3. In the Express Modem control panel, choose your country. Select the modem port in your terminal program.

You can't take the adapter away while a program uses the modem. Quit the program first. Mac software doesn't cope with
an adapter that disappears in the middle of a call.

### Calling another Snow on the same computer

You don't need to set anything up. Start two Snows, connect the adapter in both, and dial any number that isn't in the
phone book. Every other Snow on the computer with an adapter rings.

In a terminal program:

1. In the Snow that answers, wait for `RING`, then type `ATA`. To answer by itself after two rings, type `ATS0=2`
   beforehand.
2. In the Snow that calls, type `ATDT1234567`. Use tone dialling (`ATDT`), not pulse dialling.
3. The modems negotiate. When both show `CONNECT`, whatever you type appears on the other side.

### Calling a Snow on another computer

Open **Ports → Channel A (modem) → GeoPort phone line...**. You set two things there:

- **Take calls on UDP port**: the port on which calls from other computers come in (47380 by default). Leave it off
  in a Snow that only calls out.
- **Phone book**: one entry for each Snow on another computer. Each entry needs two things:
  - **Number**: a telephone number that you make up, for example `5550100`. It's the number you dial on the Mac to
    call that Snow, so it isn't anyone's real telephone number. It must contain digits; spaces and dashes are
    ignored, so `555-0100` and `5550100` are the same number. Each number can be in the book only once.
  - **Address**: where that Snow takes calls, as `host:port`. The host is an IP address or a name, for example
    `192.168.1.20:47380` or `myhome.example.net:47380`.

  Dialling a number in the book calls the Snow at its address.

The phone book also decides who may call you. A Snow only takes calls from computers that are in its phone book.
To be called, add an entry with the caller's address. It needs a number too, but any made-up number will do, as
you won't dial it; the port in its address doesn't matter either.

Example, with Snow A on a computer at 192.168.1.10 calling Snow B at 192.168.1.20:

| Snow | Take calls on UDP port | Phone book |
|------|------------------------|------------|
| A    | off                    | `5550100` → `192.168.1.20:47380` |
| B    | 47380                  | `5550111` → `192.168.1.10:47380` |

A dials `ATDT5550100`, and B rings.

Two Snows on the same computer can't take calls on the same port. Give each its own port. Ports 47360 to 47375 belong
to Snow's exchange for the Snows on one computer and can't be used as a listen port.

### Over the internet

The computer that takes calls must be reachable from the internet on its UDP port. The computer that calls needs no
port opened.

- **Automatic**: Snow asks your router to forward the port with UPnP. The dialog shows the result: the public address
  to give to the people who call you, or why the router didn't forward the port. Snow renews the forward while it
  runs and removes it when the port changes.
- **By hand**: if your router doesn't do UPnP, forward the UDP port to the computer running Snow yourself. Reserve
  that computer's address in the router's DHCP settings, so the forward keeps pointing at it.

Callers put your public address in their phone book. If it changes from time to time, a dynamic DNS name keeps it
reachable under one name. Some internet providers share one public address between customers (CGNAT). If yours does,
you can't take calls from the internet, but you can still call out to others.

A call uses about 0.45 Mbit/s in each direction. Snow sends each piece of sound three times, so occasional lost
packets don't break a modem connection.

### Phone calls with Apple Phone

1. Tick **Machine → Sound input from host microphone**, so the Mac hears your microphone. The Mac's sound plays on
   your computer's speakers as usual.
2. Open Apple Phone in both Snows. Dial the other Snow's number in one of them.
3. The other Snow rings. Answer it in Apple Phone and talk. When one side hangs up, the other side's line goes
   silent; hang up there too.

A headset helps: with speakers and an open microphone, the other side hears its own voice back.

### Troubleshooting

- **Nothing rings on the other computer**: the caller isn't in its phone book. Snow logs
  `a call from …, not in the phone book`. Also check that the number you dial matches a phone book entry exactly.
  Otherwise the call goes to the Snows on your own computer.
- **"Can't take calls on UDP port …: address in use"**: another program, or another Snow on the same computer,
  already uses the port. Choose another port.
- **`NO CARRIER` while connecting**: speed changes make it worse. Leave the emulation speed alone during a call and
  don't fast-forward.
- **`BLACKLISTED`**: Express Modem blocks a number after repeated failed calls, as the rules of some countries
  require. Dial another number from the phone book, or restart the Mac.
- **The adapter's menu item is greyed out**: a program is using the modem. Quit it.

Modem connections are tested up to V.32bis (14,400 bit/s) with error correction (LAP-M) and compression (V.42bis).
Fax hasn't been tested.
