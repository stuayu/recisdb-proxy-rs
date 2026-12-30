<script setup lang="ts">
import { computed } from 'vue'
import { splitAribText } from '../composables/aribText'

const props = defineProps<{ text: string }>()
const segments = computed(() => splitAribText(props.text))
</script>

<template>
  <template v-for="(segment, index) in segments" :key="index"><span v-if="segment.badge" class="arib-badge">{{ segment.text }}</span><template v-else>{{ segment.text }}</template></template>
</template>
