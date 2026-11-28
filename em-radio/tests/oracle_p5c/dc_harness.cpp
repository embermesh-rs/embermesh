// P5c oracle: the duty-cycle window arithmetic of ZephCore LoRaRadio::startReceive, extracted verbatim by the
// Rust test into `dc_extract.inc`. stdin: "sf bw_hz preamble wake_us" per line; stdout: "none" or "rx sleep".
#include <stdio.h>
#include <stdint.h>
#define CONFIG_ZEPHCORE_LORA_DC_MIN_SYMBOLS 8
#define CONFIG_ZEPHCORE_LORA_DC_MARGIN_PCT 5
#define LOG_INF(...) ((void)0)
#define LOG_DBG(...) ((void)0)
#define LOG_ERR(...) ((void)0)
#define UINT32_MAX_ 0xffffffffu
struct lora_modem_config { uint32_t datarate; uint32_t bandwidth; uint16_t preamble_len; };
static uint32_t bandwidth_to_hz(uint32_t v) { return v; }
#include "dc_fn.inc"  // static uint16_t rxDutyDetectSymbols(...) extracted verbatim

struct Out { int ok; uint32_t rx, sleep; };
static uint32_t _dc_last_rx_us = UINT32_MAX_, _dc_last_sleep_us = 0;
static void window(const struct lora_modem_config &cfg, uint32_t trans_us_in, Out *res)
{
	res->ok = 0;
	const uint32_t trans_x = trans_us_in; (void)trans_x;
#define hwWakeupTimeUs() trans_x
#include "dc_extract.inc"
#undef hwWakeupTimeUs
}

int main()
{
	unsigned sf, bw, p, w;
	while (scanf("%u %u %u %u", &sf, &bw, &p, &w) == 4) {
		lora_modem_config cfg{sf, bw, (uint16_t)p};
		Out o;
		window(cfg, w, &o);
		if (o.ok) printf("%u %u\n", o.rx, o.sleep); else printf("none\n");
	}
}
