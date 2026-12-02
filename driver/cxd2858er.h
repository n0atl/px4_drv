// SPDX-License-Identifier: GPL-2.0-only
/*
 * Sony CXD2858ER driver definitions (cxd2858er.h)
 *
 * Copyright (c) 2018-2021 nns779
 */

#ifndef __CXD2858ER_H__
#define __CXD2858ER_H__

#ifdef __linux__
#include <linux/types.h>
#include <linux/device.h>
#elif defined(_WIN32) || defined(_WIN64)
#include "misc_win.h"
#endif

#include "i2c_comm.h"

struct cxd2858er_config {
	u32 xtal;
	struct {
		bool lna;
	} ter;
	struct {
		bool lna;
	} sat;
};

enum cxd2858er_system {
	CXD2858ER_UNSPECIFIED_SYSTEM = 0,
	CXD2858ER_ISDB_T_SYSTEM,
	CXD2858ER_ISDB_S_SYSTEM,
	CXD2858ER_ISDB_C_SYSTEM
};

struct cxd2858er_tuner {
	const struct device *dev;
	const struct i2c_comm_master *i2c;
	u8 i2c_addr;
	struct cxd2858er_config config;
	enum cxd2858er_system system;
};

#ifdef __cplusplus
extern "C" {
#endif
int cxd2858er_init(struct cxd2858er_tuner *tuner);
int cxd2858er_term(struct cxd2858er_tuner *tuner);

int cxd2858er_set_params_t(struct cxd2858er_tuner *tuner,
			   enum cxd2858er_system system,
			   u32 freq, u32 bandwidth);
int cxd2858er_set_params_c(struct cxd2858er_tuner *tuner,
			   u32 freq, u32 bandwidth);
/*
 * ISDB-C で使うチューナー設定の組み合わせを選びます。
 *   0: 旧 ISDB-C (DVB-C 由来) 設定。0x62 が水晶と合わず局部発振がずれます。
 *      旧設定に合わせて補正した ChSet との互換用です。
 *   1: ISDB-T と同じ設定一式 (実験用)
 *   2: ISDB-C 設定のうち、0x62 (基準分周) だけを ISDB-T と同じ水晶依存値へ戻す
 *   3: 2 に加え、0x91 と 0x63-0x66 (PLL ループ設定) も ISDB-T と同じ値へ戻す (実験用)
 * cxd2858er_set_params_c() は 0 と同じです。
 */
int cxd2858er_set_params_c_profile(struct cxd2858er_tuner *tuner,
				   u32 freq, u32 bandwidth, unsigned int profile);
int cxd2858er_set_params_s(struct cxd2858er_tuner *tuner,
			   enum cxd2858er_system system,
			   u32 freq, u32 symbol_rate);
int cxd2858er_stop(struct cxd2858er_tuner *tuner);
#ifdef __cplusplus
}
#endif

#endif
