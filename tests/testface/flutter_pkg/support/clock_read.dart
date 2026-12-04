// Reached through the `test/support` symlink: the compiled program may
// name this file under a path dartq does not spell, which must leave its
// guard unproven rather than proven unexecuted.
int year() => DateTime.now().year;
