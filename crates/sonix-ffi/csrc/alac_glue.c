/*
 * alac.c declares host_bigendian extern and leaves the definition to its
 * caller (alacdec.c in the C player). A wrong value silently byte-swaps every
 * sample; the C code probes it at run time, the compiler knows it here.
 */
int host_bigendian = __BYTE_ORDER__ == __ORDER_BIG_ENDIAN__;
