// A wall-clock read in a function only an optimized caller reaches: the
// tester must still report the function compiled once it ran.
@pragma('vm:prefer-inline')
int stamp() => DateTime.now().millisecond;

int pick(int i, bool read) => read ? stamp() : i;
