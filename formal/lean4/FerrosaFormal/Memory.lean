import FerrosaFormal.Foundations.GuardedReach
import FerrosaFormal.Foundations.Datalog
import FerrosaFormal.Memory.TruncationRefuses
import FerrosaFormal.Memory.ShareFloor
import FerrosaFormal.Memory.TagAccess
import FerrosaFormal.Memory.RetentionSweep
import FerrosaFormal.Memory.DerivedTags
import FerrosaFormal.Memory.Kleene
import FerrosaFormal.Memory.Approvals
import FerrosaFormal.Memory.Lifecycle
import FerrosaFormal.Memory.EffectiveRules
import FerrosaFormal.Memory.Forget
import FerrosaFormal.Memory.ForgetConsent
import FerrosaFormal.Memory.Retention
import FerrosaFormal.Memory.LearnerIngest

/-! Memory area.  First wave: X-12, X-15 (with foundation F-02), X-10, MEM-25.  Second wave:
F-03 / MEM-08 (with the X-12 connection), X-11, MEM-10.  Third wave: X-14, X-13, MEM-06 (on
the suite foundations F-09, F-10 and the workspace policy); MEM-01, MEM-02 (with F-05 / X-08),
MEM-03 (with F-04), MEM-04, MEM-22 (with F-04 and F-05).
See `formal/lean4/README.md`, section "Memory". -/
