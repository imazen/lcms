// Declare the CRT functions before renaming calls in the C oracle.
#include <math.h>

double lcms_cref_atan(double);
double lcms_cref_atan2(double, double);
double lcms_cref_cos(double);
double lcms_cref_exp(double);
double lcms_cref_log(double);
double lcms_cref_log10(double);
double lcms_cref_pow(double, double);
double lcms_cref_sin(double);

#define atan  lcms_cref_atan
#define atan2 lcms_cref_atan2
#define cos   lcms_cref_cos
#define exp   lcms_cref_exp
#define log   lcms_cref_log
#define log10 lcms_cref_log10
#define pow   lcms_cref_pow
#define sin   lcms_cref_sin
