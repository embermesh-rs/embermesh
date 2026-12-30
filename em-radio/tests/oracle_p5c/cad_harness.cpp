// Oracle: ZephCore's real CadController.cpp plus the LoRaRadio::formatCadStatus text, which the
// Rust test extracts from adapters/radio/LoRaRadio.cpp into `fmt_extract.inc` (never edited).
// Reads a script on stdin, writes one result line per query. Not shipped.
#include <stdio.h>
#include <stdint.h>
#include <string.h>
#include <stdlib.h>
// The test passes -DCAD_CONTROLLER_CPP="<ZephCore tree>/zephcore/adapters/radio/CadController.cpp"
// (ZEPHCORE_UPSTREAM, as for the other oracle tests); the default is the sibling checkout layout.
#ifndef CAD_CONTROLLER_CPP
#define CAD_CONTROLLER_CPP "../../../../../zephcore/zephcore/adapters/radio/CadController.cpp"
#endif
// `decayStats` is private from ZephCore 1.19.2 on; the `decay` op calls it.
#define private public
#include CAD_CONTROLLER_CPP
#undef private

using namespace mesh;

struct Hw : CadHw {
	uint8_t base = 0, pmin = 0, pmax = 0;
	int8_t programmed = 0;
	uint8_t hwCadBasePeak() override { return base; }
	uint8_t hwCadPeakMin() override { return pmin; }
	uint8_t hwCadPeakMax() override { return pmax; }
	void hwCadSetPeakOffset(int8_t o) override { programmed = o; }
};

struct R {
	Hw hw;
	CadController _cad{hw};
	uint32_t _rssi_bursts = 0, _rssi_spread_sum = 0, _rssi_degenerate = 0;
	uint32_t _rssi_reads_ok = 0, _rssi_reads_busy = 0, _rssi_bursts_abandoned = 0, _rssi_dc_blocked = 0;
	// ZephCore 1.18.3, not yet ported: confirm re-reads and below-thermal-floor drops, which
	// EmberMesh does not count. The test expects these exact values (see `as_zc_1_18_3` in
	// p5c_oracle.rs).
	uint32_t _rssi_confirms = 0, _rssi_below_min = 0;
	uint8_t cad_symbols = 4;
	uint8_t getLbtCadSymbols() { return hw.base ? cad_symbols : 0; }
	uint32_t cad_rx_ms = 0;
	uint8_t hwCadBasePeak() { return hw.base; }
	uint32_t hwCadRxTimeoutMs() { return cad_rx_ms; }
	int formatCadStatus(char *buf, int cap);
};

#include "fmt_extract.inc"

int main()
{
	static R r;
	char line[256];
	while (fgets(line, sizeof line, stdin)) {
		char op[16];
		long a = 0, b = 0, c = 0, d = 0, e = 0, f = 0, g = 0;
		int n = sscanf(line, "%15s %ld %ld %ld %ld %ld %ld %ld", op, &a, &b, &c, &d, &e, &f, &g);
		(void)n;
		if (!strcmp(op, "hw")) { r.hw.base = a; r.hw.pmin = b; r.hw.pmax = c; }
		else if (!strcmp(op, "cadrx")) r.cad_rx_ms = a;
		else if (!strcmp(op, "sym")) r.cad_symbols = a;
		else if (!strcmp(op, "cfg")) r._cad.configure(a, (int8_t)b, c, d);
		else if (!strcmp(op, "probe")) r._cad.recordProbe((int8_t)a, b);
		else if (!strcmp(op, "pend")) r._cad.setPending((int8_t)a, b);
		// As LoRaRadio calls it: only with a probe pending (with none it indexes outside the
		// level table). The Rust side ignores a resolve with nothing pending.
		else if (!strcmp(op, "res")) { if (r._cad.hasPending()) r._cad.resolvePending(a); }
		else if (!strcmp(op, "adapt")) r._cad.adapt();
		else if (!strcmp(op, "relax")) printf("relax %d\n", r._cad.relaxOnTxStarvation());
		else if (!strcmp(op, "decay")) r._cad.decayStats();
		else if (!strcmp(op, "reset")) r._cad.resetStats();
		else if (!strcmp(op, "visit")) r._cad.beginVisit(a);
		else if (!strcmp(op, "endvisit")) r._cad.endVisit();
		else if (!strcmp(op, "pick")) printf("pick %d\n", r._cad.pickProbeLevel());
		else if (!strcmp(op, "burst")) {
			r._rssi_bursts = a; r._rssi_spread_sum = b; r._rssi_degenerate = c;
			r._rssi_reads_ok = d; r._rssi_reads_busy = e; r._rssi_bursts_abandoned = f; r._rssi_dc_blocked = g;
		}
		else if (!strcmp(op, "fmt")) {
			static char buf[1024];
			memset(buf, 0, sizeof buf);
			int cap = (int)a;
			int ret = r.formatCadStatus(buf, cap);
			printf("fmt %d |", ret);
			for (const char *p = buf; *p; p++) { if (*p == '\n') printf("\\n"); else putchar(*p); }
			printf("\n");
		}
	}
	return 0;
}
