// Timer globals are gap #17 and not exposed by sinter run.
setTimeout(() => {
  throw new Error("timer callback should not run in this fixture");
}, 0);
