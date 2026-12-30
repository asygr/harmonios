// Exercise the production pager reset and reclamation wait without guest assets.
#include "data_pager.h"

int main() {
    HmDataPager pager;
    pager.Reset();
    pager.Reset();
    // No mapped pages: Fault must refuse the address, but linking this real
    // method also ensures the split statistics helpers are present.
    return pager.Fault(0) ? 1 : 0;
}
