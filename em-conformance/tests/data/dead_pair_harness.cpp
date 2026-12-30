// Drives ZephCore's own helpers/FwdFilter.cpp from stdin, one operation per line, and prints what
// it does, so em-conformance can replay the same operations into the Rust port and compare.
//
//   Q <route> <type> <len> <hexpayload|-> <now> <enforce> <sweep>   on_request: "Q <refused>"
//   P <route> <type> <len> <hexpayload|-> <now>             note_reply:       "P"
//   H <now>                                                 hourly:           "H"
//   C <now> <enabled> <sweep> <line>                        command:          "C <cmd> <reply>"
//   S <now>                                                 save:             "S <ok> <hex>"
//   L <now> <hex>                                           load:             "L <ok>"
//   Z                                                       clear_counters + mark_saved: "Z"
// After every operation: "= used dead dirty urgent req anon probes timed_out last swept last_swept".
#include <FwdFilter.h>
#include <iostream>
#include <sstream>
#include <string>
#include <vector>
#include <stdio.h>

static const uint8_t SELF = 0x42;

// ZephCore's `Packet::Packet()` (src/Packet.cpp), which the rest of that file keeps out of reach
// (it needs the logging and hashing of the full firmware).
mesh::Packet::Packet() {
    header = 0;
    path_len = 0;
    payload_len = 0;
}

static std::vector<uint8_t> unhex(const std::string& s) {
    std::vector<uint8_t> v;
    if (s == "-") return v;
    for (size_t i = 0; i + 1 < s.size(); i += 2) v.push_back((uint8_t)std::stoi(s.substr(i, 2), nullptr, 16));
    return v;
}

struct Mem { std::vector<uint8_t> b; size_t pos = 0; };
static bool memPut(const uint8_t* buf, size_t len, void* ctx) {
    Mem* m = (Mem*)ctx; m->b.insert(m->b.end(), buf, buf + len); return true;
}
static bool memGet(uint8_t* buf, size_t len, void* ctx) {
    Mem* m = (Mem*)ctx;
    if (m->pos + len > m->b.size()) return false;
    memcpy(buf, &m->b[m->pos], len); m->pos += len; return true;
}

static mesh::Packet mk(int route, int type, int len, const std::vector<uint8_t>& pl) {
    mesh::Packet p;
    memset(p.payload, 0, sizeof(p.payload));
    p.header = (uint8_t)(route | (type << PH_TYPE_SHIFT));
    for (size_t i = 0; i < pl.size() && i < sizeof(p.payload); i++) p.payload[i] = pl[i];
    p.payload_len = (uint8_t)len;
    return p;
}

static void state(const FwdFilter& f) {
    const FwdFilter::Slot* l = f.lastSlot();
    printf("= %d %d %d %d %u %u %u %u %d %u %d\n", f.numUsed(), f.numDead(), f.dirty(), f.urgent(),
           (unsigned)f.refusedReq(), (unsigned)f.refusedAnon(), (unsigned)f.probes(),
           (unsigned)f.timedOut(), l ? (int)(l - &f.slot(0)) : -1,
           (unsigned)f.refusedSweep(), f.lastSwept() ? 1 : 0);
}

int main() {
    static FwdFilter f;
    std::string line;
    while (std::getline(std::cin, line)) {
        std::istringstream in(line);
        char op;
        in >> op;
        if (op == 'Q' || op == 'P') {
            int route, type, len; std::string hex; unsigned now;
            in >> route >> type >> len >> hex >> now;
            mesh::Packet p = mk(route, type, len, unhex(hex));
            if (op == 'Q') {
                int enforce, sweep; in >> enforce >> sweep;
                printf("Q %d\n", f.onRequest(&p, (uint16_t)now, enforce != 0, SELF, sweep != 0) ? 1 : 0);
            } else {
                f.noteReply(&p, (uint16_t)now);
                printf("P\n");
            }
        } else if (op == 'H') {
            unsigned now; in >> now;
            f.hourly((uint16_t)now);
            printf("H\n");
        } else if (op == 'C') {
            unsigned now; int en, sweep; in >> now >> en >> sweep;
            std::string rest;
            std::getline(in, rest);
            if (!rest.empty() && rest[0] == ' ') rest.erase(0, 1);
            char r[161]; r[0] = 0;
            int c = f.command(rest.c_str(), r, sizeof(r), (uint16_t)now, en != 0, sweep != 0);
            printf("C %d %s\n", c, r);
        } else if (op == 'S') {
            unsigned now; in >> now;
            Mem m;
            bool ok = f.save(memPut, &m, (uint16_t)now);
            printf("S %d ", ok);
            for (uint8_t b : m.b) printf("%02x", b);
            printf("\n");
        } else if (op == 'L') {
            unsigned now; std::string hex; in >> now >> hex;
            Mem m; m.b = unhex(hex);
            bool ok = f.load(memGet, &m, m.b.size(), (uint16_t)now);
            printf("L %d\n", ok);
        } else if (op == 'Z') {
            f.clearCounters();
            f.markSaved();
            printf("Z\n");
        }
        state(f);
        if (op == 'D') {}
    }
    // Final dump of every slot.
    for (int i = 0; i < FwdFilter::SLOTS; i++) {
        const FwdFilter::Slot& s = f.slot(i);
        printf("slot %d %02x%02x%02x%02x %u %u %u %u %u %u %u %u\n", i, s.key[0], s.key[1], s.key[2], s.key[3],
               s.dst, s.flags, s.streak, s.rate, s.refused, s.t_streak, s.t_fwd, s.t_use);
    }
    return 0;
}
