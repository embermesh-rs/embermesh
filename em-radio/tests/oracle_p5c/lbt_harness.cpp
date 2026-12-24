// Oracle: ZephCore's listen-before-talk slot width, CAD length and counter text, which the Rust test
// extracts from adapters/radio/LoRaRadio.cpp into `lbt_extract.inc` (never edited). Reads one case
// per line on stdin (sf, bandwidth in kHz, requested symbols, has CAD, clear, busy, busy-then-rx,
// errors, gate) and writes `<slot ms> <symbols> |<text>`. Not shipped.
#include <stdio.h>
#include <stdint.h>

typedef uint32_t atomic_t;
static uint32_t atomic_get(const atomic_t *v) { return *v; }

struct Prefs { float bw; };

struct R {
	Prefs prefs;
	const Prefs *_prefs = &prefs;
	bool _has_radio_override = false;
	float _override_bw = 0;
	uint8_t sf = 0, base = 0, _cad_symbols = 4;
	uint32_t _lbt_clear = 0, _lbt_busy = 0, _lbt_err = 0, _lbt_gate = 0;
	atomic_t _lbt_busy_rx = 0;
	uint8_t hwCadBasePeak() { return base; }
	uint8_t getActiveSpreadingFactor() const { return sf; }
	uint16_t getActiveBandwidthKHzX10() const;
	uint32_t getLbtSlotMs();
	uint8_t getLbtCadSymbols();
	int formatLbtCounters(char *buf, int cap);
};

#include "lbt_extract.inc"

int main()
{
	R r;
	unsigned sf, sym, cad, clr, busy, rx, err, gate;
	float bw;

	while (scanf("%u %f %u %u %u %u %u %u %u", &sf, &bw, &sym, &cad, &clr, &busy, &rx, &err,
		     &gate) == 9) {
		char buf[256];

		r.sf = sf;
		r.prefs.bw = bw;
		r._cad_symbols = sym;
		r.base = cad ? 22 : 0;
		r._lbt_clear = clr;
		r._lbt_busy = busy;
		r._lbt_busy_rx = rx;
		r._lbt_err = err;
		r._lbt_gate = gate;
		r.formatLbtCounters(buf, sizeof buf);
		printf("%u %u |%s\n", (unsigned)r.getLbtSlotMs(), (unsigned)r.getLbtCadSymbols(), buf);
	}
	return 0;
}
