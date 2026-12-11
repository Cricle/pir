<script setup lang="ts">
import HeroSection from '@/components/home/HeroSection.vue'
import Versus from '@/components/home/Versus.vue'
import PerfCompare from '@/components/home/PerfCompare.vue'
import FieldEvidence from '@/components/home/FieldEvidence.vue'
import VerifyFlow from '@/components/home/VerifyFlow.vue'
import Quickstart from '@/components/home/Quickstart.vue'
import InstallSection from '@/components/home/InstallSection.vue'
import DocsLayers from '@/components/home/DocsLayers.vue'

/**
 * The landing page makes one claim and proves it, then hands over to the handbook.
 *
 *   1. what is it, and how do I get it          (Hero — install, above the fold)
 *   2. why this instead of pi                   (Versus — six rows, three numbers)
 *   3. what does it cost to start               (PerfCompare — measured, reproducible)
 *   4. does the real thing work, on a real key  (FieldEvidence — artefacts + screens)
 *   5. what does "finished" actually mean       (VerifyFlow — the centrepiece)
 *   6. how do I run it                          (Quickstart — three commands)
 *   7. where do I get the binary                (InstallSection — archives + SDK)
 *   8. what do I read next, for my task         (DocsLayers — seven reading layers)
 *
 * The order matters: the measured block proves process overhead, so the next
 * block has to answer the question a reader is already asking ("fine, but did
 * it do the job?"). That is FieldEvidence, and it is the only section on this
 * page that shows the terminal. VerifyFlow then explains the mechanism those
 * frames come from.
 *
 * The full upstream matrix and the task-cost charts stay on Features: they are
 * reference material. The strip and the measured block above are the scannable
 * versions, and the measured block says explicitly that it is not task cost.
 */
</script>

<template>
  <div>
    <HeroSection />
    <Versus />
    <PerfCompare />
    <FieldEvidence />
    <VerifyFlow />
    <Quickstart />
    <InstallSection />
    <DocsLayers />
  </div>
</template>